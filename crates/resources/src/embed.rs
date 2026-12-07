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
    accounting::{cost_micros, text_bound, text_tokens},
    capabilities,
    ledger::{self, Terminal},
    model::{EmbedPurpose, EmbedRequest, EmbedResult},
    paid::{self, Spec, Ticket},
    requests::{self, Ask},
    state::State,
};

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EmbedBody {
    inputs: Vec<String>,
    /// `document` (the default) or `query`.
    #[serde(default)]
    purpose: EmbedPurpose,
    /// Accepted only when it equals the resource's dimensions (a caller's assertion).
    #[serde(default)]
    dimensions: Option<u32>,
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
    let span_trace = t.trace.child();
    let start_ns = crate::telemetry::Telemetry::now_unix_nano();
    let started = std::time::Instant::now();
    let spec = t
        .model
        .embed
        .clone()
        .ok_or_else(|| ApiError::new(Code::UnsupportedCapability))?;
    let _slot = match paid::dispatch(&state, &t, gone.cancelled()).await {
        Ok(s) => s,
        Err(released) => {
            state.telemetry.record_ticket_outcome(
                &t,
                &span_trace,
                "embeddings",
                &spec.model,
                None,
                start_ns,
                started.elapsed().as_secs_f64(),
                None,
                crate::telemetry::record::BillingCommit::ReleasedNoCharge {
                    confirmed: released.confirmed,
                },
                None,
                Some(released.code.as_str()),
            );
            return Err(ApiError::new(released.code).request(id));
        }
    };
    let bound = (text_bound(inputs.iter().map(String::as_str)), 0);
    let model_name = spec.model.clone();
    let req = EmbedRequest {
        model: spec.model,
        inputs,
        dimensions: spec.dimensions,
        request_hash: t.request_hash.clone(),
        purpose,
        trace: state.telemetry.outbound_trace(&span_trace),
    };
    let raw = tokio::select! {
        r = t.provider.embed(req) => r.map_err(|e| (e.no_charge_proof, "provider_error")),
        _ = sleep_until(t.deadline) => Err((false, "deadline")),
        _ = state.shutdown.cancelled() => Err((false, "shutdown")),
    };
    let (result, provider_usage, terminal) = match raw {
        Ok(r) if r.input_tokens < 0 => (
            Err(()),
            None,
            Terminal::unresolved("invalid_usage", None, bound, t.model.pricing),
        ),
        Ok(r) if !r.vectors.iter().all(|v| v.iter().all(|f| f.is_finite())) => (
            Err(()),
            Some((r.input_tokens, 0)),
            Terminal::unresolved(
                "invalid_response",
                Some((r.input_tokens, 0)),
                bound,
                t.model.pricing,
            ),
        ),
        Ok(r) => {
            let inp = r.input_tokens;
            let terminal = Terminal::Settled {
                input: inp,
                output: 0,
                cost: t.model.pricing.map(|p| cost_micros(&p, inp, 0)),
            };
            (Ok(r), Some((inp, 0)), terminal)
        }
        Err((true, _)) => (Err(()), None, Terminal::NoCharge),
        Err((false, reason)) => (
            Err(()),
            None,
            Terminal::unresolved(reason, None, bound, t.model.pricing),
        ),
    };
    let finish = ledger::finish_and_record(db, &state.metrics, id, terminal).await;
    let err_code = if !finish.confirmed {
        Some(Code::Unavailable.as_str())
    } else {
        result.is_err().then_some(Code::UpstreamFailed.as_str())
    };
    state.telemetry.record_ticket_outcome(
        &t,
        &span_trace,
        "embeddings",
        &model_name,
        None,
        start_ns,
        started.elapsed().as_secs_f64(),
        None,
        crate::telemetry::record::BillingCommit::FromLedger {
            proposed: &terminal,
            transition: finish.transition.as_ref(),
            confirmed: finish.confirmed,
            provider_usage,
        },
        None,
        err_code,
    );
    if !finish.confirmed {
        requests::finish(db, &state.metrics, id, Code::Unavailable.as_str()).await;
        return Err(ApiError::new(Code::Unavailable).request(id));
    }
    match result {
        Ok(result) => {
            if finish_row {
                requests::finish(db, &state.metrics, id, "ok").await;
            }
            Ok(Embedded { result, terminal })
        }
        Err(_) => {
            requests::finish(db, &state.metrics, id, Code::UpstreamFailed.as_str()).await;
            Err(ApiError::new(Code::UpstreamFailed))
        }
    }
}

#[utoipa::path(post, path = "/_mw/api/v1/models/{resource}/embed", tag = "models", params(("resource" = String, Path), ("Idempotency-Key" = String, Header, description = "v1.<unix_seconds>.<16-128 URL-safe characters>")), request_body = EmbedBody, responses((status = 200, description = "Embeddings with usage (and usage.native)", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn handler(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(resource): PathArgs<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ask = Ask::for_app_session(&ctx, &app, &resource, Operation::ModelEmbed);
    match embed(&state, &ask, &headers, &body).await {
        Ok(r) => r,
        Err(e) => requests::refused(&state.kernel.db, &state.metrics, &ask, e)
            .await
            .into_response(),
    }
}

async fn embed(state: &State, ask: &Ask<'_>, headers: &HeaderMap, body: &Bytes) -> ApiResult<Response> {
    let mut parsed: EmbedBody = crate::body::parse(body, "embed")?;
    let chars: usize = parsed.inputs.iter().map(|s| s.chars().count()).sum();
    let limits = &state.kernel.config.limits;
    if parsed.inputs.is_empty()
        || parsed.inputs.len() > limits.model_max_items
        || chars > limits.model_max_input_chars
    {
        return Err(ApiError::validation("too many inputs or too much input")
            .field("/inputs")
            .fix(format!(
                "Send 1 to {} inputs within {} characters in all.",
                limits.model_max_items, limits.model_max_input_chars
            )));
    }
    let raw_input_hash = input_hash(&parsed)?;
    let key = paid::key(state, headers)?;
    // Authorize and check existing idempotency keys BEFORE evaluating guardrails so an
    // unauthorized caller cannot probe policies and retries never accumulate false hits or locks;
    // paid::admit_with_key re-checks inside the reservation tx.
    let snap = {
        let mut auth_conn = state.kernel.db.acquire().await?;
        kernel::authz::authorize(
            &mut auth_conn,
            ask.principal,
            ask.app,
            ask.resource,
            Operation::ModelEmbed,
        )
        .await?
    };
    let expected_hash = crate::accounting::request_hash(
        &key,
        Operation::ModelEmbed.as_str(),
        &raw_input_hash,
        ask.resource,
        snap.resource_revision,
    );
    if let Some(dup) = crate::guardrails::prepared::check_duplicate_admitted(
        &state.kernel.db,
        &state.metrics,
        ask,
        &key,
        &expected_hash,
    )
    .await?
    {
        return Ok(dup);
    }
    let pending_hits = match crate::guardrails::prepared::prepare_or_recheck_texts_cached(
        &state.kernel.db,
        &state.metrics,
        &state.guardrail_cache,
        ask,
        Some((&key, &expected_hash)),
        &mut parsed.inputs,
    )
    .await?
    {
        Ok(p) => p,
        Err(dup) => return Ok(dup),
    };
    let post_chars: usize = parsed.inputs.iter().map(|s| s.chars().count()).sum();
    if post_chars > limits.model_max_input_chars {
        return Err(ApiError::validation("too many inputs or too much input")
            .field("/inputs")
            .fix(format!(
                "Send 1 to {} inputs within {} characters in all.",
                limits.model_max_items, limits.model_max_input_chars
            )));
    }
    let spec = Spec {
        resource: ask.resource,
        op: Operation::ModelEmbed,
        input_hash: raw_input_hash,
        input_tokens: text_tokens(parsed.inputs.iter().map(String::as_str)),
        max_tokens: 0,
        idempotency_scope: None,
        failover_from: None,
        pending_hits: Some(&pending_hits),
    };
    let dims = parsed.dimensions;
    let (paid, _) =
        paid::admit_with_key(state, ask, &key, spec, |m, _| capabilities::check_embed(m, dims)).await?;
    let ticket = match paid.ticket(state, ask.ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return Ok(*duplicate),
    };
    let id = ticket.request_id;
    let model_name = ticket.model.embed.as_ref().map(|e| e.model.clone());
    let out = run(state, ticket, parsed.inputs, parsed.purpose, true).await?;
    let mut usage = out.terminal.usage();
    if let Some(n) = out.result.native.to_json() {
        usage["native"] = n;
    }
    Ok(Json(json!({
        "request_id": id,
        "model": model_name,
        "embeddings": out.result.vectors,
        "usage": usage,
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
