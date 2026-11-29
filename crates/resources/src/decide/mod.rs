//! `POST /_mw/api/v1/models/{resource}/decide`: one typed decision (`model.decide`).
//!
//! The paid lifecycle is generate's: reserve, persist dispatch intent, then settle with the
//! provider's usage. The call runs on the resource's generation endpoint (any protocol), with a
//! fixed system instruction carrying the output contract (`contract`), and the answer is held to
//! it. An answer that fails the contract is still settled, since the provider charged for it,
//! and the app gets `422 decision_invalid` without the model's text. Neither the prompt nor the
//! answer is logged or stored.
//!
//! The owner runs as a tracked task, like embed's: a caller gone before dispatch intent releases
//! without charge; after it, the owner finishes and records.

#[cfg(test)]
mod console_parity;
mod contract;
#[cfg(test)]
mod guardrail_recheck_tests;
pub mod provider_schema;
pub mod schema;

pub use contract::DecideModel;

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use futures::StreamExt;
use kernel::{
    ApiError, ApiResult, Code, PathArgs,
    authz::Operation,
    context::{AppSession, RequestCtx},
    sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{sync::oneshot, time::sleep_until};
use tokio_util::sync::CancellationToken;

use crate::{
    accounting::{chat_tokens, request_input_bound},
    ledger::{self, End, Terminal},
    model::{GenerateRequest, Native, ProviderEvent},
    paid::{self, Spec, Ticket},
    requests::{self, Ask},
    state::State,
};

/// Largest answer kept for parsing. A longer answer cannot be a valid decision envelope worth
/// keeping, so it fails the contract (it is still settled).
const MAX_ANSWER_BYTES: usize = 64 * 1024;

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecideBody {
    input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<String>,
}

#[utoipa::path(post, path = "/_mw/api/v1/models/{resource}/decide", tag = "models", params(("resource" = String, Path), ("Idempotency-Key" = String, Header, description = "v1.<unix_seconds>.<16-128 URL-safe characters>")), request_body = DecideBody, responses((status = 200, description = "The typed result with usage", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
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
        op: Operation::ModelDecide,
        api_key_id: None,
        key_monthly_budget_micros: None,
        key_tpm_limit: None,
    };
    match decide(&state, &ask, &headers, &body).await {
        Ok(r) => r,
        Err(e) => requests::refused(&state.kernel.db, &ask, e).await.into_response(),
    }
}

async fn decide(state: &State, ask: &Ask<'_>, headers: &HeaderMap, body: &Bytes) -> ApiResult<Response> {
    let mut parsed: DecideBody = crate::body::parse(body, "decide")?;
    let chars = parsed.input.chars().count() + parsed.context.as_ref().map_or(0, |c| c.chars().count());
    let max = state.kernel.config.limits.model_max_input_chars;
    if parsed.input.trim().is_empty() || chars > max {
        return Err(ApiError::validation("input is empty or too long")
            .field("/input")
            .fix(format!(
                "Send a non-empty input; input and context together within {max} characters."
            )));
    }
    let key = paid::key(state, headers)?;
    let raw_input_hash = sha256_hex(serde_json::to_vec(&parsed).map_err(ApiError::internal)?);
    // Authorize and check existing idempotency keys BEFORE evaluating guardrails so unauthorized
    // callers record zero hits/locks and identical retries never re-count hits or lock out callers.
    let (expected_hash, existing) = {
        let mut auth_conn = state.kernel.db.acquire().await?;
        let snap = kernel::authz::authorize(
            &mut auth_conn,
            ask.principal,
            ask.app,
            ask.resource,
            Operation::ModelDecide,
        )
        .await?;
        let (_, _, caps) =
            crate::config::load_revision(&mut auth_conn, ask.resource, snap.resource_revision).await?;
        if !caps.iter().any(|c| c == Operation::ModelDecide.as_str()) {
            return Err(ApiError::new(Code::UnsupportedCapability));
        }
        let expected_hash = crate::accounting::request_hash(
            &key,
            Operation::ModelDecide.as_str(),
            &raw_input_hash,
            ask.resource,
            snap.resource_revision,
        );
        let existing =
            crate::accounting::lookup_duplicate(&mut auth_conn, ask.app, ask.principal, &key, &expected_hash)
                .await?;
        (expected_hash, existing)
    };
    if let Some((orig_id, billing_state)) = existing {
        requests::admit(&state.kernel.db, ask).await?;
        return Ok(paid::duplicate(&state.kernel.db, ask.ctx.id, orig_id, &billing_state).await);
    }
    let mut texts = Vec::with_capacity(if parsed.context.is_some() { 2 } else { 1 });
    texts.push(parsed.input.clone());
    if let Some(ctx_text) = &parsed.context {
        texts.push(ctx_text.clone());
    }
    let pending_hits =
        match prepare_or_recheck_duplicate(&state.kernel.db, ask, &key, &expected_hash, &mut texts).await? {
            Ok(p) => p,
            Err(duplicate) => return Ok(duplicate),
        };
    parsed.input = texts.remove(0);
    if parsed.context.is_some() {
        parsed.context = texts.into_iter().next();
    }
    let post_chars = parsed.input.chars().count() + parsed.context.as_ref().map_or(0, |c| c.chars().count());
    if parsed.input.trim().is_empty() || post_chars > max {
        return Err(ApiError::validation("input is empty or too long after redaction")
            .field("/input")
            .fix(format!(
                "Send a non-empty input; input and context together within {max} characters."
            )));
    }
    let spec = Spec {
        resource: ask.resource,
        op: Operation::ModelDecide,
        input_hash: raw_input_hash,
        // The request the provider gets: the wrapped user message here, plus the system
        // instruction and response schema added at reservation (`paid::reserve_in`).
        input_tokens: chat_tokens(
            contract::user_message(&parsed.input, parsed.context.as_deref())
                .iter()
                .map(|m| m.content.as_str()),
        ),
        // Set from the resource's decide configuration at reservation.
        max_tokens: 0,
        idempotency_scope: None,
        failover_from: None,
    };
    let (paid, _) = paid::admit_with_key(state, ask, &key, spec, |_, _| Ok(())).await?;
    let ticket = match paid.ticket(&state.kernel.db, ask.ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return Ok(*duplicate),
    };
    let id = ticket.request_id;
    // Commit non-blocking guardrail hits only after winning the unique idempotency reservation,
    // so concurrent first attempts with the same key record at most one hit row.
    if let Err(e) = pending_hits
        .record(&state.kernel.db, id, ask.app, ask.principal, ask.api_key_id)
        .await
    {
        paid::release(&state.kernel.db, id, Code::Unavailable, "unavailable").await;
        return Err(e);
    }
    let (result, terminal, native) = run(state, ticket, parsed).await?;
    let mut usage = terminal.usage();
    let mut body = json!({ "request_id": id, "result": result });
    if let Some(n) = native.to_json() {
        usage["native"] = n;
    }
    if let Some(r) = native.normalized() {
        body["finish_reason"] = json!(r);
    }
    body["usage"] = usage;
    Ok(Json(body).into_response())
}

/// Evaluate input guardrails for `decide`; if `check_lock` fails because a concurrent first
/// attempt with the same `Idempotency-Key` just committed its hit and activated a lock, recheck
/// `idempotency_keys` and return the verified duplicate receipt instead of a lockout error.
async fn prepare_or_recheck_duplicate(
    db: &sqlx::PgPool,
    ask: &Ask<'_>,
    key: &crate::accounting::IdemKey,
    expected_hash: &str,
    texts: &mut [String],
) -> ApiResult<Result<crate::guardrails::runtime::PendingInputHits, Response>> {
    match crate::guardrails::runtime::prepare_input_texts(
        db,
        ask.ctx.id,
        ask.app,
        ask.principal,
        ask.api_key_id,
        texts,
    )
    .await
    {
        Ok(p) => Ok(Ok(p)),
        Err(e) if e.code == Code::Forbidden && e.field.as_deref() == Some("guardrail_lock") => {
            let recheck = {
                let mut conn = db.acquire().await?;
                crate::accounting::lookup_duplicate(&mut conn, ask.app, ask.principal, key, expected_hash)
                    .await?
            };
            if let Some((orig_id, billing_state)) = recheck {
                requests::admit(db, ask).await?;
                return Ok(Err(paid::duplicate(db, ask.ctx.id, orig_id, &billing_state).await));
            }
            Err(e)
        }
        Err(e) => Err(e),
    }
}

/// Spawn the owner and wait for it. Dropping this future cancels the owner only before dispatch.
async fn run(state: &State, t: Ticket, body: DecideBody) -> ApiResult<(Value, Terminal, Native)> {
    let gone = CancellationToken::new();
    let _caller = gone.clone().drop_guard();
    let (otx, orx) = oneshot::channel();
    let st = state.clone();
    state.tracker.spawn(async move {
        let _ = otx.send(own(st, t, body, gone).await);
    });
    orx.await
        .map_err(|_| ApiError::internal("decide owner ended without a result"))?
}

async fn own(
    state: State,
    t: Ticket,
    body: DecideBody,
    gone: CancellationToken,
) -> ApiResult<(Value, Terminal, Native)> {
    let db = &state.kernel.db;
    let id = t.request_id;
    // The ticket's model is the revision `paid::reserve_in` checked: it refuses one without a
    // decide configuration before reserving.
    let d = (t.model.decide.clone())
        .ok_or_else(|| ApiError::internal("decide ticket has no decide configuration"))?;
    let _slot = paid::dispatch(&state, &t, gone.cancelled())
        .await
        .map_err(ApiError::new)?;
    let req = GenerateRequest {
        model: d.model.clone(),
        system: Some(d.system_prompt()),
        messages: contract::user_message(&body.input, body.context.as_deref()),
        max_tokens: d.max_tokens(state.kernel.config.limits.model_max_output_tokens),
        request_hash: t.request_hash.clone(),
        response_format: Some(crate::model::ResponseFormat::JsonSchema(d.response_schema())),
        provider_options: None,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
    };
    let bound = (request_input_bound(&req), i64::from(req.max_tokens));
    let (usage, end, text, native) = drive(&state, &t, req).await;
    let native_finish = native.finish_reason.as_deref();
    let nothing_streamed = text.as_ref().is_some_and(String::is_empty);
    let terminal = end.terminal(
        usage,
        nothing_streamed,
        end,
        bound,
        t.model.pricing,
        native.token_breakdown(),
    );
    if ledger::finish(db, id, terminal).await.is_err() {
        tracing::error!(request_id = %id, "could not record terminal state");
    }
    let code = match end {
        End::Done => match text.as_deref().and_then(|text| contract::parse(&d, text)) {
            Some(result) => {
                requests::finish_native(db, id, "ok", native_finish).await;
                return Ok((result, terminal, native));
            }
            None => Code::DecisionInvalid,
        },
        End::Shutdown => Code::Unavailable,
        _ => Code::UpstreamFailed,
    };
    requests::finish_native(db, id, code.as_str(), native_finish).await;
    let err = ApiError::new(code).request(id);
    Err(match code {
        Code::DecisionInvalid => err.fix(
            "The answer was charged but did not match the output contract; retry, or ask an operator to raise decide.max_tokens or simplify the contract.",
        ),
        _ => err,
    })
}

/// Collect the answer text (`None` once it passes `MAX_ANSWER_BYTES`) and the last usage.
type Driven = (Option<(i64, i64)>, End, Option<String>, Native);

async fn drive(state: &State, t: &Ticket, req: GenerateRequest) -> Driven {
    let mut text = Some(String::new());
    let mut stream = tokio::select! {
        r = t.provider.generate(req) => match r {
            Ok(s) => s,
            Err(e) => return (None, End::Failed { no_charge: e.no_charge_proof }, text, Native::default()),
        },
        _ = sleep_until(t.deadline) => return (None, End::Deadline, text, Native::default()),
        _ = state.shutdown.cancelled() => return (None, End::Shutdown, text, Native::default()),
    };
    let mut usage = None;
    let mut native = Native::default();
    loop {
        let next = tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => return (usage, End::Shutdown, text, native),
            _ = sleep_until(t.deadline) => return (usage, End::Deadline, text, native),
            ev = stream.next() => ev,
        };
        match next {
            Some(Ok(ProviderEvent::Delta(delta))) => {
                text = text
                    .filter(|t| t.len() + delta.len() <= MAX_ANSWER_BYTES)
                    .map(|mut t| {
                        t.push_str(&delta);
                        t
                    });
            }
            Some(Ok(ProviderEvent::ToolCallDelta(_))) => {}
            Some(Ok(ProviderEvent::Usage { input, output })) => usage = Some((input, output)),
            Some(Ok(ProviderEvent::Native(n))) => native.merge(n),
            Some(Ok(ProviderEvent::Done)) => return (usage, End::Done, text, native),
            Some(Err(e)) => {
                return (
                    usage,
                    End::Failed {
                        no_charge: e.no_charge_proof,
                    },
                    text,
                    native,
                );
            }
            None => return (usage, End::EndedEarly, text, native),
        }
    }
}
