//! `POST /_mw/api/v1/models/{resource}/generate`: SSE generation with one owner task per
//! request. Events: `start`, `delta`*, `usage`, then exactly one `done` or `error`.
//! The owner records the terminal state and usage even when the client is gone.
//! Only the response headers fall under the server's request timeout; the stream is bounded
//! by the model deadline.

use std::{collections::VecDeque, convert::Infallible, time::Duration};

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
use serde_json::{Value, json};
use tokio::{sync::mpsc, time::sleep_until};

use crate::{
    accounting::{chat_tokens, request_input_bound, settled_cost_micros},
    capabilities::{self, ProviderOptions},
    config::ResourceConfig,
    guardrails::{
        engine::EvalStage,
        output::{GuardedEvent, OutputGuardCtx, guard_stream},
        runtime::load_policies,
    },
    ledger::{self, Terminal},
    model::{
        GenerateRequest, Message, Native, ProviderEvent, Role, StreamMsg, TokenBreakdown, tools::ToolParams,
    },
    paid::{self, Spec, Ticket},
    requests::{self, Ask},
    state::State,
};

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GenerateBody {
    #[serde(default)]
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    /// Namespaced provider options; left out of the serialized body when absent, so the input
    /// hash of a body without them is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_options: Option<ProviderOptions>,
}

/// Events buffered per client. A full buffer for longer than `stall` stops sending to that
/// client; the provider stream is still read to its end so usage settles.
pub(crate) const BUFFER: usize = 16;

/// Extract the upstream model identifier from a model resource config, falling back to `fallback`.
pub(crate) fn upstream_model_name(config: &ResourceConfig, fallback: &str) -> String {
    match config {
        ResourceConfig::Model(m) => m.generate.as_ref().map(|g| g.model.clone()).unwrap_or_default(),
        _ => fallback.to_owned(),
    }
}

/// Launch a tracked `own_stream` task for a paid model ticket and return the receiving channel.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_model_stream(
    state: &State,
    ticket: Ticket,
    config: &ResourceConfig,
    fallback_model: &str,
    system: Option<String>,
    messages: Vec<Message>,
    max_tokens: u32,
    provider_options: Option<ProviderOptions>,
    tool_params: ToolParams,
    start: Value,
    buffer: usize,
) -> (String, mpsc::Receiver<StreamMsg>) {
    let model = upstream_model_name(config, fallback_model);
    let req = GenerateRequest {
        model: model.clone(),
        system,
        messages,
        max_tokens,
        request_hash: ticket.request_hash.clone(),
        response_schema: None,
        provider_options,
        tools: tool_params.tools,
        tool_choice: tool_params.tool_choice,
        parallel_tool_calls: tool_params.parallel_tool_calls,
    };
    let (tx, rx) = mpsc::channel::<StreamMsg>(buffer);
    state
        .tracker
        .spawn(own_stream(state.clone(), ticket, req, start, tx));
    (model, rx)
}

#[utoipa::path(post, path = "/_mw/api/v1/models/{resource}/generate", tag = "models", params(("resource" = String, Path), ("Idempotency-Key" = String, Header, description = "v1.<unix_seconds>.<16-128 URL-safe characters>")), request_body = GenerateBody, responses((status = 200, description = "Server-sent events: start, delta*, usage (with native), then done (finish_reason, native) or error", content_type = "text/event-stream", body = String), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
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
        api_key_id: None,
        key_monthly_budget_micros: None,
        key_tpm_limit: None,
    };
    let output_policies = match load_policies(&state.kernel.db, Some(&app.app_id), EvalStage::Output).await {
        Ok(p) => p,
        Err(e) => return requests::refused(&state.kernel.db, &ask, e).await.into_response(),
    };
    let (paid, parsed, admitted) = match admit(&state, &ask, &headers, &body).await {
        Ok(v) => v,
        Err(e) => return requests::refused(&state.kernel.db, &ask, e).await.into_response(),
    };
    let ticket = match paid.ticket(&state.kernel.db, ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return *duplicate,
    };
    let request_id = ticket.request_id;
    let model = upstream_model_name(&admitted.config, "");
    let start = json!({
        "request_id": request_id,
        "model": model,
        "release": admitted.release,
        "resource_revision": ticket.revision,
    });
    let (_, rx) = spawn_model_stream(
        &state,
        ticket,
        &admitted.config,
        "",
        parsed.system,
        parsed.messages,
        parsed.max_tokens,
        parsed.provider_options,
        ToolParams::default(),
        start,
        BUFFER,
    );
    let stream = guard_stream(
        rx,
        VecDeque::new(),
        OutputGuardCtx {
            db: state.kernel.db.clone(),
            request_id,
            app_id: app.app_id,
            principal_id: app.session.principal.id,
            api_key_id: None,
            policies: output_policies,
        },
    )
    .filter_map(|ev| async move { guarded_to_sse(ev).map(Ok::<_, Infallible>) });
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
        .into_response();
    resp.headers_mut()
        .insert("cache-control", axum::http::HeaderValue::from_static("no-store"));
    resp
}

fn guarded_to_sse(ev: GuardedEvent) -> Option<Event> {
    Some(match ev {
        GuardedEvent::Start(v) => event("start", v),
        GuardedEvent::Delta(text) => event("delta", json!({ "text": text })),
        GuardedEvent::ToolCallDelta(_) => return None,
        GuardedEvent::Usage { usage_json, .. } => event("usage", usage_json),
        GuardedEvent::Done {
            finish_reason,
            native,
        } => {
            let mut done = json!({});
            if let Some(r) = finish_reason {
                done["finish_reason"] = json!(r);
            }
            if let Some(n) = native {
                done["native"] = n;
            }
            event("done", done)
        }
        GuardedEvent::Blocked(message) => {
            event("error", json!({ "code": "content_filter", "message": message }))
        }
        GuardedEvent::BufferLimitExceeded => event(
            "error",
            json!({
                "code": "content_filter",
                "message": "Response exceeded guardrail buffer limit.",
            }),
        ),
        GuardedEvent::GuardrailError => event(
            "error",
            json!({
                "code": "upstream_failed",
                "message": "Output guardrail check failed.",
            }),
        ),
        GuardedEvent::StreamError(code) => event("error", json!({ "code": code })),
    })
}

async fn admit(
    state: &State,
    ask: &Ask<'_>,
    headers: &HeaderMap,
    body: &Bytes,
) -> ApiResult<(paid::Paid, GenerateBody, requests::Admitted)> {
    let limits = &state.kernel.config.limits;
    let mut parsed: GenerateBody = crate::body::parse(body, "generate")?;
    let chars: usize = parsed
        .messages
        .iter()
        .map(|m| m.content.chars().count())
        .sum::<usize>()
        + parsed.system.as_ref().map_or(0, |s| s.chars().count());
    if parsed.messages.is_empty() || parsed.messages.len() > kernel::config::MODEL_MAX_ITEMS {
        return Err(ApiError::validation("too many messages or too much input")
            .field("/messages")
            .fix(format!("Send 1 to {} messages.", kernel::config::MODEL_MAX_ITEMS)));
    }
    if parsed.messages.iter().any(|m| {
        m.role == Role::Tool || !m.tool_calls.is_empty() || m.tool_call_id.is_some() || m.tool_name.is_some()
    }) {
        return Err(ApiError::validation(
            "tool messages and tool_calls are only supported on /v1/chat/completions",
        )
        .field("/messages"));
    }
    if chars > limits.model_max_input_chars {
        return Err(ApiError::validation("too many messages or too much input")
            .field("/messages")
            .fix(format!(
                "Keep system and message text within {} characters in all.",
                limits.model_max_input_chars
            )));
    }
    if parsed.max_tokens == 0 || parsed.max_tokens > limits.model_max_output_tokens {
        return Err(ApiError::validation("max_tokens is outside the allowed range")
            .field("/max_tokens")
            .fix(format!(
                "Use a max_tokens from 1 to {}.",
                limits.model_max_output_tokens
            )));
    }
    let raw_input_hash = sha256_hex(serde_json::to_vec(&parsed).map_err(ApiError::internal)?);
    crate::guardrails::runtime::evaluate_input(
        &state.kernel.db,
        ask.ctx.id,
        ask.app,
        ask.principal,
        ask.api_key_id,
        &mut parsed.system,
        &mut parsed.messages,
        &mut [],
    )
    .await?;
    let spec = Spec {
        resource: ask.resource,
        op: Operation::ModelGenerate,
        input_hash: raw_input_hash,
        input_tokens: chat_tokens(
            parsed
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .chain(parsed.system.as_deref()),
        ),
        max_tokens: parsed.max_tokens,
        idempotency_scope: None,
        failover_from: None,
    };
    let (options, max_tokens) = (parsed.provider_options.as_ref(), parsed.max_tokens);
    let check =
        |m: &crate::config::ModelConfig, shape| capabilities::check_generate(m, shape, options, max_tokens);
    let (paid, admitted) = paid::admit(state, ask, headers, spec, check).await?;
    Ok((paid, parsed, admitted))
}

/// How a provider call ended (generate and decide), or why the client left (generate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Done,
    Failed { no_charge: bool },
    EndedEarly,
    Disconnected,
    SlowClient,
    Deadline,
    Shutdown,
}

impl End {
    /// The ledger's terminal state after dispatch intent. Usage settles only a stream the
    /// provider ended with `Done`, even after the client left: usage seen before a failure or
    /// deadline may not be the provider's final count. Only the provider's own proof that nothing
    /// was sent, with nothing streamed, releases without charge. `reason` names an unresolved end.
    pub(crate) fn terminal(
        self,
        usage: Option<(i64, i64)>,
        nothing_streamed: bool,
        reason: Self,
        bound: (i64, i64),
        pricing: Option<crate::config::Pricing>,
        breakdown: TokenBreakdown,
    ) -> Terminal {
        match (usage, self) {
            (Some((input, output)), Self::Done) => Terminal::Settled {
                input,
                output,
                cost: pricing.map(|p| settled_cost_micros(&p, input, output, breakdown)),
            },
            (None, Self::Failed { no_charge: true }) if nothing_streamed => Terminal::NoCharge,
            (usage, _) => Terminal::unresolved(reason.reason(), usage, bound, pricing),
        }
    }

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

async fn send(state: &State, tx: &mpsc::Sender<StreamMsg>, msg: StreamMsg) -> Result<(), SendErr> {
    match tokio::time::timeout(state.stall, tx.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(SendErr::Closed),
        Err(_) => Err(SendErr::Stalled),
    }
}

/// The owner: dispatch, stream, then record the terminal state exactly once.
pub(crate) async fn own_stream(
    state: State,
    t: Ticket,
    req: GenerateRequest,
    start: serde_json::Value,
    tx: mpsc::Sender<StreamMsg>,
) {
    let db = &state.kernel.db;
    let id = t.request_id;
    let _ = send(&state, &tx, StreamMsg::Start(start)).await;
    // A client already gone (or leaving while queued) releases before dispatch intent.
    let slot = match paid::dispatch(&state, &t, tx.closed()).await {
        Ok(slot) => slot,
        Err(code) => {
            let _ = send(
                &state,
                &tx,
                StreamMsg::Usage {
                    usage_json: Terminal::NoCharge.usage(),
                    input_tokens: None,
                    output_tokens: None,
                },
            )
            .await;
            let _ = send(
                &state,
                &tx,
                StreamMsg::Error {
                    code: code.as_str(),
                    no_charge: true,
                },
            )
            .await;
            return;
        }
    };
    let bound = (request_input_bound(&req), i64::from(req.max_tokens));
    let Driven {
        usage,
        end,
        client,
        deltas,
        native,
    } = drive(&state, &t, req, &tx).await;
    drop(slot);
    let terminal = end.terminal(
        usage,
        deltas == 0,
        client.unwrap_or(end),
        bound,
        t.model.pricing,
        native.token_breakdown(),
    );
    if ledger::finish(db, id, terminal).await.is_err() {
        tracing::error!(request_id = %id, "could not record terminal state");
    }
    let outcome = client.unwrap_or(end).outcome();
    requests::finish_native(db, id, outcome, native.finish_reason.as_deref()).await;
    if client.is_some() {
        return;
    }
    let (input_tokens, output_tokens) = match terminal {
        Terminal::Settled { input, output, .. } => (Some(input), Some(output)),
        _ => (None, None),
    };
    let mut usage_json = terminal.usage();
    let native_json = native.to_json();
    if let Some(n) = &native_json {
        usage_json["native"] = n.clone();
    }
    if send(
        &state,
        &tx,
        StreamMsg::Usage {
            usage_json,
            input_tokens,
            output_tokens,
        },
    )
    .await
    .is_ok()
    {
        let last = match end {
            End::Done => StreamMsg::Done {
                finish_reason: native.normalized(),
                native: native_json,
            },
            other => StreamMsg::Error {
                code: other.outcome(),
                no_charge: matches!(terminal, Terminal::NoCharge),
            },
        };
        let _ = send(&state, &tx, last).await;
    }
}

/// What the provider stream did, and whether the client left first.
struct Driven {
    usage: Option<(i64, i64)>,
    /// How the provider stream ended (never `Disconnected` or `SlowClient`).
    end: End,
    /// `Disconnected` or `SlowClient` once the client stopped taking events.
    client: Option<End>,
    deltas: usize,
    native: Native,
}

/// Stream the provider's answer to the client. When the client leaves or stops reading, nothing
/// more is sent, but the provider is still read until it ends or the deadline passes: many
/// providers report usage only at the end, and the ledger must record what was billed.
async fn drive(state: &State, t: &Ticket, req: GenerateRequest, tx: &mpsc::Sender<StreamMsg>) -> Driven {
    let mut out = Driven {
        usage: None,
        end: End::EndedEarly,
        client: None,
        deltas: 0,
        native: Native::default(),
    };
    let call = t.provider.generate(req);
    tokio::pin!(call);
    let mut stream = loop {
        tokio::select! {
            _ = tx.closed(), if out.client.is_none() => out.client = Some(End::Disconnected),
            r = &mut call => match r {
                Ok(s) => break s,
                Err(e) => {
                    out.end = End::Failed { no_charge: e.no_charge_proof };
                    return out;
                }
            },
            _ = sleep_until(t.deadline) => {
                out.end = End::Deadline;
                return out;
            }
            _ = state.shutdown.cancelled() => {
                out.end = End::Shutdown;
                return out;
            }
        }
    };
    loop {
        let next = tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => None,
            _ = tx.closed(), if out.client.is_none() => {
                out.client = Some(End::Disconnected);
                continue;
            }
            _ = sleep_until(t.deadline) => {
                out.end = End::Deadline;
                return out;
            }
            ev = stream.next() => Some(ev),
        };
        let Some(next) = next else {
            out.end = End::Shutdown;
            return out;
        };
        match next {
            Some(Ok(ProviderEvent::Delta(text))) => {
                out.deltas += 1;
                if out.client.is_none() {
                    match send(state, tx, StreamMsg::Delta(text)).await {
                        Ok(()) => {}
                        Err(SendErr::Closed) => out.client = Some(End::Disconnected),
                        Err(SendErr::Stalled) => out.client = Some(End::SlowClient),
                    }
                }
            }
            Some(Ok(ProviderEvent::ToolCallDelta(delta))) => {
                out.deltas += 1;
                if out.client.is_none() {
                    match send(state, tx, StreamMsg::ToolCallDelta(delta)).await {
                        Ok(()) => {}
                        Err(SendErr::Closed) => out.client = Some(End::Disconnected),
                        Err(SendErr::Stalled) => out.client = Some(End::SlowClient),
                    }
                }
            }
            Some(Ok(ProviderEvent::Usage { input, output })) => out.usage = Some((input, output)),
            Some(Ok(ProviderEvent::Native(n))) => out.native.merge(n),
            Some(Ok(ProviderEvent::Done)) => {
                out.end = End::Done;
                return out;
            }
            Some(Err(e)) => {
                out.end = End::Failed {
                    no_charge: e.no_charge_proof,
                };
                return out;
            }
            None => return out,
        }
    }
}
