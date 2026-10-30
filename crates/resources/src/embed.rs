//! `POST /_mw/api/v1/models/{resource}/embed` and the owner task shared with vector search's
//! query embedding. The owner runs as a tracked task, so a dropped handler cannot lose usage.
//! A caller that is gone before dispatch intent is committed releases without charge.

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult, Code, PathArgs,
    authz::Operation,
    context::{AppSession, RequestCtx},
    sha256_hex,
};
use serde::Deserialize;
use serde_json::json;
use tokio::{sync::oneshot, time::sleep_until};
use tokio_util::sync::CancellationToken;

use crate::{
    accounting::cost_micros,
    ledger::{self, Terminal},
    model::{EmbedPurpose, EmbedRequest, EmbedResult},
    paid::{self, Spec, Ticket},
    requests::{self, Ask},
    state::State,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmbedBody {
    inputs: Vec<String>,
    /// `document` (the default) or `query`.
    #[serde(default)]
    purpose: EmbedPurpose,
}

pub struct Embedded {
    pub result: EmbedResult,
    pub terminal: Terminal,
}

/// Spawn the owner and wait for it. Dropping this future (the caller left) cancels the owner
/// only before dispatch; after that the owner finishes and records. `finish_row` closes the
/// request row on success (false when a search continues).
pub async fn run(
    state: &State,
    t: Ticket,
    inputs: Vec<String>,
    purpose: EmbedPurpose,
    finish_row: bool,
) -> ApiResult<Embedded> {
    let gone = CancellationToken::new();
    let _caller = gone.clone().drop_guard();
    let (otx, orx) = oneshot::channel();
    let st = state.clone();
    state.tracker.spawn(async move {
        let _ = otx.send(own(st, t, inputs, purpose, finish_row, gone).await);
    });
    orx.await
        .map_err(|_| ApiError::internal("embed owner ended without a result"))?
}

async fn own(
    state: State,
    t: Ticket,
    inputs: Vec<String>,
    purpose: EmbedPurpose,
    finish_row: bool,
    gone: CancellationToken,
) -> ApiResult<Embedded> {
    let db = &state.kernel.db;
    let id = t.request_id;
    let spec = t
        .model
        .embed
        .clone()
        .ok_or_else(|| ApiError::new(Code::UnsupportedCapability))?;
    let _slot = paid::dispatch(&state, &t, gone.cancelled())
        .await
        .map_err(ApiError::new)?;
    let req = EmbedRequest {
        model: spec.model,
        inputs,
        dimensions: spec.dimensions,
        request_hash: t.request_hash.clone(),
        purpose,
    };
    let result = tokio::select! {
        r = t.provider.embed(req) => r.map_err(|e| (e.no_charge_proof, "provider_error")),
        _ = sleep_until(t.deadline) => Err((false, "deadline")),
        _ = state.shutdown.cancelled() => Err((false, "shutdown")),
    };
    let terminal = match &result {
        Ok(r) => Terminal::Settled {
            input: r.input_tokens,
            output: 0,
            cost: t.model.pricing.map(|p| cost_micros(&p, r.input_tokens, 0)),
        },
        Err((true, _)) => Terminal::NoCharge,
        Err((false, reason)) => Terminal::Unresolved(reason),
    };
    if ledger::finish(db, id, terminal).await.is_err() {
        tracing::error!(request_id = %id, "could not record terminal state");
    }
    match result {
        Ok(result) => {
            if finish_row {
                requests::finish(db, id, "ok").await;
            }
            Ok(Embedded { result, terminal })
        }
        Err(_) => {
            requests::finish(db, id, Code::UpstreamFailed.as_str()).await;
            Err(ApiError::new(Code::UpstreamFailed))
        }
    }
}

pub async fn handler(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(resource): PathArgs<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ask = Ask {
        ctx: &ctx,
        app: &app.app_id,
        principal: app.session.principal.id,
        resource: &resource,
        op: Operation::ModelEmbed,
    };
    match embed(&state, &ask, &headers, &body).await {
        Ok(r) => r,
        Err(e) => requests::refused(&state.kernel.db, &ask, e).await.into_response(),
    }
}

async fn embed(state: &State, ask: &Ask<'_>, headers: &HeaderMap, body: &Bytes) -> ApiResult<Response> {
    let parsed: EmbedBody =
        serde_json::from_slice(body).map_err(|_| ApiError::validation("invalid embed body"))?;
    let chars: usize = parsed.inputs.iter().map(|s| s.chars().count()).sum();
    let limits = &state.kernel.config.limits;
    if parsed.inputs.is_empty()
        || parsed.inputs.len() > limits.model_max_items
        || chars > limits.model_max_input_chars
    {
        return Err(ApiError::validation("too many inputs or too much input"));
    }
    let spec = Spec {
        resource: ask.resource,
        op: Operation::ModelEmbed,
        input_hash: input_hash(&parsed)?,
        input_chars: chars,
        max_tokens: 0,
    };
    let (paid, _) = paid::admit(state, ask, headers, spec).await?;
    let ticket = match paid.ticket(&state.kernel.db, ask.ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return Ok(duplicate),
    };
    let id = ticket.request_id;
    let model_name = ticket.model.embed.as_ref().map(|e| e.model.clone());
    let out = run(state, ticket, parsed.inputs, parsed.purpose, true).await?;
    Ok(Json(json!({
        "request_id": id,
        "model": model_name,
        "embeddings": out.result.vectors,
        "usage": out.terminal.usage(),
    }))
    .into_response())
}

/// Document embeds hash their inputs alone, as before `purpose` existed; a query embed also
/// hashes its purpose, so one key cannot be replayed with the other purpose.
fn input_hash(b: &EmbedBody) -> ApiResult<String> {
    let inputs = serde_json::to_vec(&b.inputs).map_err(ApiError::internal)?;
    Ok(match b.purpose {
        EmbedPurpose::Document => sha256_hex(inputs),
        EmbedPurpose::Query => sha256_hex([b"query\n".as_slice(), &inputs].concat()),
    })
}
