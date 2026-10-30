//! `POST /_mw/api/v1/models/{resource}/generate`: SSE generation with one owner task per
//! request. Events: `start`, `delta`*, `usage`, then exactly one `done` or `error`.
//! The owner records the terminal state and usage even when the client is gone.
//! Only the response headers fall under the server's request timeout; the stream is bounded
//! by the model deadline.

use std::{convert::Infallible, time::Duration};

use axum::{
    body::Bytes,
    extract::State as AxState,
    http::HeaderMap,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures::StreamExt;
use kernel::{
    ApiError, ApiResult, Code, PathArgs,
    authz::Operation,
    context::{AppSession, RequestCtx},
    sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{sync::mpsc, time::sleep_until};

use crate::{
    accounting::cost_micros,
    config::ResourceConfig,
    ledger::{self, Terminal},
    model::{GenerateRequest, Message, ProviderEvent},
    paid::{self, Spec, Ticket},
    requests::{self, Ask},
    state::State,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateBody {
    #[serde(default)]
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
}

/// Events buffered per client. A full buffer for longer than `stall` cancels the stream.
const BUFFER: usize = 16;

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
        op: Operation::ModelGenerate,
    };
    let (paid, parsed, admitted) = match admit(&state, &ask, &headers, &body).await {
        Ok(v) => v,
        Err(e) => return requests::refused(&state.kernel.db, &ask, e).await.into_response(),
    };
    let ticket = match paid.ticket(&state.kernel.db, ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return duplicate,
    };
    let model = match &admitted.config {
        ResourceConfig::Model(m) => m.generate.as_ref().map(|g| g.model.clone()).unwrap_or_default(),
        _ => String::new(),
    };
    let req = GenerateRequest {
        model: model.clone(),
        system: parsed.system,
        messages: parsed.messages,
        max_tokens: parsed.max_tokens,
        request_hash: ticket.request_hash.clone(),
        response_schema: None,
    };
    let (tx, rx) = mpsc::channel::<Event>(BUFFER);
    let start = json!({
        "request_id": ticket.request_id,
        "model": model,
        "release": admitted.release,
        "resource_revision": ticket.revision,
    });
    state.tracker.spawn(own(state.clone(), ticket, req, start, tx));
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|e| (Ok::<_, Infallible>(e), rx))
    });
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
        .into_response();
    resp.headers_mut()
        .insert("cache-control", axum::http::HeaderValue::from_static("no-store"));
    resp
}

async fn admit(
    state: &State,
    ask: &Ask<'_>,
    headers: &HeaderMap,
    body: &Bytes,
) -> ApiResult<(paid::Paid, GenerateBody, requests::Admitted)> {
    let limits = &state.kernel.config.limits;
    let parsed: GenerateBody =
        serde_json::from_slice(body).map_err(|_| ApiError::validation("invalid generate body"))?;
    let chars: usize = parsed
        .messages
        .iter()
        .map(|m| m.content.chars().count())
        .sum::<usize>()
        + parsed.system.as_ref().map_or(0, |s| s.chars().count());
    if parsed.messages.is_empty()
        || parsed.messages.len() > limits.model_max_items
        || chars > limits.model_max_input_chars
    {
        return Err(ApiError::validation("too many messages or too much input"));
    }
    if parsed.max_tokens == 0 || parsed.max_tokens > limits.model_max_output_tokens {
        return Err(ApiError::validation("max_tokens is outside the allowed range"));
    }
    let spec = Spec {
        resource: ask.resource,
        op: Operation::ModelGenerate,
        input_hash: sha256_hex(serde_json::to_vec(&parsed).map_err(ApiError::internal)?),
        input_chars: chars,
        max_tokens: parsed.max_tokens,
    };
    let (paid, admitted) = paid::admit(state, ask, headers, spec).await?;
    Ok((paid, parsed, admitted))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Done,
    Failed { no_charge: bool },
    EndedEarly,
    Disconnected,
    SlowClient,
    Deadline,
    Shutdown,
}

impl End {
    fn reason(self) -> &'static str {
        match self {
            Self::Done => "no_usage",
            Self::Failed { .. } => "provider_error",
            Self::EndedEarly => "stream_ended",
            Self::Disconnected => "client_disconnect",
            Self::SlowClient => "slow_client",
            Self::Deadline => "deadline",
            Self::Shutdown => "shutdown",
        }
    }

    /// Request outcome: `ok`, a stable error code, or the client-side reason.
    fn outcome(self) -> &'static str {
        match self {
            Self::Done => "ok",
            Self::Failed { .. } | Self::EndedEarly | Self::Deadline => Code::UpstreamFailed.as_str(),
            Self::Shutdown => Code::Unavailable.as_str(),
            Self::Disconnected | Self::SlowClient => self.reason(),
        }
    }
}

fn event(name: &str, data: serde_json::Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

enum SendErr {
    Closed,
    Stalled,
}

async fn send(state: &State, tx: &mpsc::Sender<Event>, ev: Event) -> Result<(), SendErr> {
    match tokio::time::timeout(state.stall, tx.send(ev)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(SendErr::Closed),
        Err(_) => Err(SendErr::Stalled),
    }
}

/// The owner: dispatch, stream, then record the terminal state exactly once.
async fn own(
    state: State,
    t: Ticket,
    req: GenerateRequest,
    start: serde_json::Value,
    tx: mpsc::Sender<Event>,
) {
    let db = &state.kernel.db;
    let id = t.request_id;
    let _ = send(&state, &tx, event("start", start)).await;
    // A client already gone (or leaving while queued) releases before dispatch intent.
    let slot = match paid::dispatch(&state, &t, tx.closed()).await {
        Ok(slot) => slot,
        Err(code) => {
            let _ = send(&state, &tx, event("usage", Terminal::NoCharge.usage())).await;
            let _ = send(&state, &tx, event("error", json!({ "code": code.as_str() }))).await;
            return;
        }
    };
    let (usage, end, deltas) = drive(&state, &t, req, &tx).await;
    drop(slot);
    // After dispatch intent, only the provider's own proof can release without charge. Usage
    // settles only a stream that ended with `Done`: usage seen before a failure, disconnect or
    // deadline may not be the provider's final count.
    let terminal = match (usage, end) {
        (Some((input, output)), End::Done) => Terminal::Settled {
            input,
            output,
            cost: t.model.pricing.map(|p| cost_micros(&p, input, output)),
        },
        (None, End::Failed { no_charge: true }) if deltas == 0 => Terminal::NoCharge,
        (_, end) => Terminal::Unresolved(end.reason()),
    };
    if ledger::finish(db, id, terminal).await.is_err() {
        tracing::error!(request_id = %id, "could not record terminal state");
    }
    requests::finish(db, id, end.outcome()).await;
    if send(&state, &tx, event("usage", terminal.usage())).await.is_ok() {
        let last = match end {
            End::Done => event("done", json!({})),
            other => event("error", json!({ "code": other.outcome() })),
        };
        let _ = send(&state, &tx, last).await;
    }
}

type Driven = (Option<(i64, i64)>, End, usize);

async fn drive(state: &State, t: &Ticket, req: GenerateRequest, tx: &mpsc::Sender<Event>) -> Driven {
    let mut stream = tokio::select! {
        // Dispatch intent is committed: a client leaving now, even before the provider
        // answers, may have caused a charge, so it is `unresolved`, never released.
        _ = tx.closed() => return (None, End::Disconnected, 0),
        r = t.provider.generate(req) => match r {
            Ok(s) => s,
            Err(e) => return (None, End::Failed { no_charge: e.no_charge_proof }, 0),
        },
        _ = sleep_until(t.deadline) => return (None, End::Deadline, 0),
        _ = state.shutdown.cancelled() => return (None, End::Shutdown, 0),
    };
    let mut usage = None;
    let mut deltas = 0usize;
    loop {
        let next = tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => return (usage, End::Shutdown, deltas),
            _ = tx.closed() => return (usage, End::Disconnected, deltas),
            _ = sleep_until(t.deadline) => return (usage, End::Deadline, deltas),
            ev = stream.next() => ev,
        };
        match next {
            Some(Ok(ProviderEvent::Delta(text))) => {
                deltas += 1;
                match send(state, tx, event("delta", json!({ "text": text }))).await {
                    Ok(()) => {}
                    Err(SendErr::Closed) => return (usage, End::Disconnected, deltas),
                    Err(SendErr::Stalled) => return (usage, End::SlowClient, deltas),
                }
            }
            Some(Ok(ProviderEvent::Usage { input, output })) => usage = Some((input, output)),
            Some(Ok(ProviderEvent::Done)) => return (usage, End::Done, deltas),
            Some(Err(e)) => {
                return (
                    usage,
                    End::Failed {
                        no_charge: e.no_charge_proof,
                    },
                    deltas,
                );
            }
            None => return (usage, End::EndedEarly, deltas),
        }
    }
}
