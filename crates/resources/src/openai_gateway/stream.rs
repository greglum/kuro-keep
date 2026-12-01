//! Streaming SSE response builder for `/v1/chat/completions`, delegating output-guardrail
//! buffering and evaluation to `guardrails::output::guard_stream`.

use std::{collections::VecDeque, convert::Infallible, pin::Pin, sync::Arc, time::Duration};

use axum::{
    http::HeaderValue,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures::{Stream, StreamExt};
use kernel::{ApiError, Code};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    guardrails::{
        engine::PolicySpec,
        output::{CollectedOutput, GuardedEvent, OutputGuardCtx, guard_stream},
    },
    model::{StreamMsg, TokenBreakdown},
    process_metrics::ProcessMetrics,
};

pub(super) fn openai_usage_json(
    input_tokens: i64,
    output_tokens: i64,
    breakdown: TokenBreakdown,
) -> serde_json::Value {
    let input = input_tokens.max(0);
    let output = output_tokens.max(0);
    let clamped = breakdown.clamp_to_totals(input, output);
    let mut usage = json!({
        "prompt_tokens": input,
        "completion_tokens": output,
        "total_tokens": input.saturating_add(output),
    });
    if let Some(cached) = clamped.cache_read {
        usage["prompt_tokens_details"] = json!({ "cached_tokens": cached });
    }
    if let Some(reasoning) = clamped.reasoning {
        usage["completion_tokens_details"] = json!({ "reasoning_tokens": reasoning });
    }
    usage
}

pub(super) fn map_finish_reason(r: Option<&'static str>) -> &'static str {
    match r {
        Some("tool_use") => "tool_calls",
        Some(other) => other,
        None => "stop",
    }
}

pub(crate) fn error_from_stream_code(code: &str) -> ApiError {
    match code {
        "forbidden" => ApiError::new(Code::Forbidden),
        "not_found" => ApiError::with_message(Code::NotFound, "Previous response not found."),
        "overloaded" => ApiError::new(Code::Overloaded),
        "unavailable" => ApiError::new(Code::Unavailable),
        _ => ApiError::new(Code::UpstreamFailed),
    }
}

/// Error for a failed [`CollectedOutput`], shared by the non-streaming HTTP gateways.
/// Callers render `Ok` themselves; passing it here fails closed as an internal error.
pub(crate) fn collected_failure_error(output: CollectedOutput) -> ApiError {
    let rejected = |msg: String| ApiError::with_message(Code::ValidationFailed, msg).field("guardrail");
    match output {
        CollectedOutput::Blocked(msg) => rejected(msg),
        CollectedOutput::BufferLimitExceeded => {
            rejected("Response exceeded guardrail buffer limit.".to_owned())
        }
        CollectedOutput::GuardrailError(e) => e,
        CollectedOutput::StreamError(code) => error_from_stream_code(code),
        CollectedOutput::UnexpectedEof => ApiError::new(Code::UpstreamFailed),
        CollectedOutput::Ok { .. } => ApiError::new(Code::Internal),
    }
}

pub(super) struct StreamParams {
    pub rx: mpsc::Receiver<StreamMsg>,
    pub pending: VecDeque<StreamMsg>,
    pub id: String,
    pub model: String,
    pub created: i64,
    pub include_usage: bool,
    pub db: PgPool,
    pub metrics: Arc<ProcessMetrics>,
    pub request_id: Uuid,
    pub app_id: String,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub output_policies: Vec<PolicySpec>,
    pub response_format: Option<crate::model::ResponseFormat>,
    pub route_id: Option<String>,
    pub target_model: String,
}

struct StreamFold {
    inner: Pin<Box<dyn Stream<Item = GuardedEvent> + Send>>,
    queue: VecDeque<Event>,
    id: String,
    model: String,
    created: i64,
    include_usage: bool,
    role_sent: bool,
    saw_tool_calls: bool,
    finished: bool,
    input_tokens: i64,
    output_tokens: i64,
    breakdown: TokenBreakdown,
}

fn chunk_event(id: &str, model: &str, created: i64, delta: serde_json::Value, finish: Option<&str>) -> Event {
    Event::default().data(
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish,
            }]
        })
        .to_string(),
    )
}

fn push_role(st: &mut StreamFold) {
    if !st.role_sent {
        st.role_sent = true;
        st.queue.push_back(chunk_event(
            &st.id,
            &st.model,
            st.created,
            json!({ "role": "assistant", "content": "" }),
            None,
        ));
    }
}

fn push_finish(st: &mut StreamFold, reason: &'static str, with_usage: bool) {
    push_role(st);
    st.queue.push_back(chunk_event(
        &st.id,
        &st.model,
        st.created,
        json!({}),
        Some(reason),
    ));
    if with_usage && st.include_usage {
        st.queue.push_back(
            Event::default().data(
                json!({
                    "id": st.id,
                    "object": "chat.completion.chunk",
                    "created": st.created,
                    "model": st.model,
                    "choices": [],
                    "usage": openai_usage_json(st.input_tokens, st.output_tokens, st.breakdown),
                })
                .to_string(),
            ),
        );
    }
    st.queue.push_back(Event::default().data("[DONE]"));
    st.finished = true;
}

pub(crate) fn attach_routing_headers(resp: &mut Response, route_id: Option<&str>, target_model: &str) {
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(target_model) {
        h.insert("x-kurokeep-model", v);
    }
    if let Some(r) = route_id
        && let Ok(v) = HeaderValue::from_str(r)
    {
        h.insert("x-kurokeep-route", v);
    }
}

pub(super) fn stream_chat_response(p: StreamParams) -> Response {
    let route_id = p.route_id;
    let target_model = p.target_model;
    let inner = Box::pin(guard_stream(
        p.rx,
        p.pending,
        OutputGuardCtx {
            db: p.db,
            metrics: p.metrics,
            request_id: p.request_id,
            app_id: p.app_id,
            principal_id: p.principal_id,
            api_key_id: p.api_key_id,
            policies: p.output_policies,
            response_format: p.response_format,
        },
    ));
    let init = StreamFold {
        inner,
        queue: VecDeque::new(),
        id: p.id,
        model: p.model,
        created: p.created,
        include_usage: p.include_usage,
        role_sent: false,
        saw_tool_calls: false,
        finished: false,
        input_tokens: 0,
        output_tokens: 0,
        breakdown: TokenBreakdown::default(),
    };
    let stream = futures::stream::unfold(init, |mut st| async move {
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return Some((Ok::<_, Infallible>(ev), st));
            }
            if st.finished {
                return None;
            }
            match st.inner.next().await? {
                GuardedEvent::Start(_) => {}
                GuardedEvent::Delta(text) => {
                    push_role(&mut st);
                    st.queue.push_back(chunk_event(
                        &st.id,
                        &st.model,
                        st.created,
                        json!({ "content": text }),
                        None,
                    ));
                }
                GuardedEvent::ToolCallDelta(d) if d.only_reports_invalid_signature() => {}
                GuardedEvent::ToolCallDelta(d) => {
                    push_role(&mut st);
                    st.saw_tool_calls = true;
                    let mut func = json!({ "arguments": d.arguments_delta });
                    if let Some(name) = d.name {
                        func["name"] = json!(name);
                    }
                    let mut tc = json!({
                        "index": d.index,
                        "function": func,
                    });
                    if let Some(id) = d.id {
                        tc["id"] = json!(id);
                        tc["type"] = json!("function");
                    }
                    if let Some(sig) = d.thought_signature.filter(|s| !s.is_empty()) {
                        tc["extra_content"] = json!({ "google": { "thought_signature": sig } });
                    }
                    st.queue.push_back(chunk_event(
                        &st.id,
                        &st.model,
                        st.created,
                        json!({ "tool_calls": [tc] }),
                        None,
                    ));
                }
                GuardedEvent::Usage {
                    input_tokens,
                    output_tokens,
                    breakdown,
                    ..
                } => {
                    st.input_tokens = input_tokens.unwrap_or(0);
                    st.output_tokens = output_tokens.unwrap_or(0);
                    st.breakdown = breakdown;
                }
                GuardedEvent::Done { finish_reason, .. } => {
                    let mapped = if st.saw_tool_calls && matches!(finish_reason, None | Some("stop")) {
                        "tool_calls"
                    } else {
                        map_finish_reason(finish_reason)
                    };
                    push_finish(&mut st, mapped, true);
                }
                GuardedEvent::Blocked(_) => {
                    push_finish(&mut st, "content_filter", true);
                }
                GuardedEvent::BufferLimitExceeded => {
                    push_finish(&mut st, "content_filter", false);
                }
                GuardedEvent::GuardrailError => {
                    st.queue.push_back(
                        Event::default().data(
                            json!({
                                "error": {
                                    "message": "Output guardrail check failed.",
                                    "type": "server_error",
                                    "param": null,
                                    "code": "guardrail_error",
                                }
                            })
                            .to_string(),
                        ),
                    );
                    st.queue.push_back(Event::default().data("[DONE]"));
                    st.finished = true;
                }
                GuardedEvent::StreamError(code) => {
                    st.queue.push_back(
                        Event::default().data(
                            json!({
                                "error": {
                                    "message": "Generation failed.",
                                    "type": "upstream_error",
                                    "param": null,
                                    "code": code,
                                }
                            })
                            .to_string(),
                        ),
                    );
                    st.queue.push_back(Event::default().data("[DONE]"));
                    st.finished = true;
                }
            }
        }
    });
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
        .into_response();
    let h = resp.headers_mut();
    h.insert("cache-control", HeaderValue::from_static("no-store"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    attach_routing_headers(&mut resp, route_id.as_deref(), &target_model);
    resp
}
