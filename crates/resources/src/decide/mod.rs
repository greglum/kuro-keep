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
    accounting::{chat_tokens, cost_micros, request_input_bound},
    body::Keys,
    ledger::{self, Terminal},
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
struct DecideBody {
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
    };
    match decide(&state, &ask, &headers, &body).await {
        Ok(r) => r,
        Err(e) => requests::refused(&state.kernel.db, &ask, e).await.into_response(),
    }
}

async fn decide(state: &State, ask: &Ask<'_>, headers: &HeaderMap, body: &Bytes) -> ApiResult<Response> {
    const KEYS: Keys = Keys::Obj(&[("input", Keys::Any), ("context", Keys::Any)]);
    let parsed: DecideBody = crate::body::parse(body, &KEYS, "decide")?;
    let chars = parsed.input.chars().count() + parsed.context.as_ref().map_or(0, |c| c.chars().count());
    let max = state.kernel.config.limits.model_max_input_chars;
    if parsed.input.trim().is_empty() || chars > max {
        return Err(ApiError::validation("input is empty or too long")
            .field("/input")
            .fix(format!(
                "Send a non-empty input; input and context together within {max} characters."
            )));
    }
    let spec = Spec {
        resource: ask.resource,
        op: Operation::ModelDecide,
        input_hash: sha256_hex(serde_json::to_vec(&parsed).map_err(ApiError::internal)?),
        // The request the provider gets: the wrapped user message here, plus the system
        // instruction and response schema added at reservation (`paid::reserve_in`).
        input_tokens: chat_tokens(
            contract::user_message(&parsed.input, parsed.context.as_deref())
                .iter()
                .map(|m| m.content.as_str()),
        ),
        // Set from the resource's decide configuration at reservation.
        max_tokens: 0,
    };
    let (paid, _) = paid::admit(state, ask, headers, spec, |_, _| Ok(())).await?;
    let ticket = match paid.ticket(&state.kernel.db, ask.ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return Ok(*duplicate),
    };
    let id = ticket.request_id;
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

/// How the provider call ended.
enum End {
    Done,
    Failed { no_charge: bool },
    EndedEarly,
    Deadline,
    Shutdown,
}

async fn own(
    state: State,
    t: Ticket,
    body: DecideBody,
    gone: CancellationToken,
) -> ApiResult<(Value, Terminal, Native)> {
    let db = &state.kernel.db;
    let id = t.request_id;
    // Admission refuses a revision without a decide configuration; if one gets here anyway, the
    // hold is released without charge, since nothing was sent.
    let Some(d) = t.model.decide.clone() else {
        if ledger::finish(db, id, Terminal::NoCharge).await.is_err() {
            tracing::error!(request_id = %id, "could not release reservation");
        }
        requests::finish(db, id, Code::UnsupportedCapability.as_str()).await;
        return Err(ApiError::new(Code::UnsupportedCapability).request(id));
    };
    let _slot = paid::dispatch(&state, &t, gone.cancelled())
        .await
        .map_err(ApiError::new)?;
    let req = GenerateRequest {
        model: d.model.clone(),
        system: Some(d.system_prompt()),
        messages: contract::user_message(&body.input, body.context.as_deref()),
        max_tokens: d.max_tokens(state.kernel.config.limits.model_max_output_tokens),
        request_hash: t.request_hash.clone(),
        response_schema: Some(d.response_schema()),
        provider_options: None,
    };
    let bound = (request_input_bound(&req), i64::from(req.max_tokens));
    let (usage, end, text, native) = drive(&state, &t, req).await;
    let native_finish = native.finish_reason.as_deref();
    // As in generate: only a stream that ended `Done` settles, and only the provider's proof
    // that nothing was sent releases without charge.
    let terminal = match (usage, &end) {
        (Some((input, output)), End::Done) => Terminal::Settled {
            input,
            output,
            cost: t.model.pricing.map(|p| cost_micros(&p, input, output)),
        },
        (None, End::Failed { no_charge: true }) if text.as_ref().is_some_and(String::is_empty) => {
            Terminal::NoCharge
        }
        (usage, end) => {
            let reason = match end {
                End::Done => "no_usage",
                End::Failed { .. } => "provider_error",
                End::EndedEarly => "stream_ended",
                End::Deadline => "deadline",
                End::Shutdown => "shutdown",
            };
            Terminal::unresolved(reason, usage, bound, t.model.pricing)
        }
    };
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
