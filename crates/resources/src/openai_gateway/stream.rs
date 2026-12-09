//! Streaming SSE response builder for `/v1/chat/completions`, delegating output-guardrail
//! buffering and evaluation to `guardrails::output::guard_stream`.

use std::{collections::VecDeque, convert::Infallible, pin::Pin, sync::Arc};

use axum::response::{Response, sse::Event};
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
    model::{StreamAbort, StreamMsg, TokenBreakdown},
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
        "conflict" => ApiError::new(Code::Conflict),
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
    pub output_policies: std::sync::Arc<[PolicySpec]>,
    pub response_format: Option<crate::model::ResponseFormat>,
    pub abort: StreamAbort,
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
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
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
                    "usage": match (st.input_tokens, st.output_tokens) {
                        (Some(i), Some(o)) => openai_usage_json(i, o, st.breakdown),
                        _ => serde_json::Value::Null,
                    },
                })
                .to_string(),
            ),
        );
    }
    st.queue.push_back(Event::default().data("[DONE]"));
    st.finished = true;
}

fn push_error(st: &mut StreamFold, message: &str, error_type: &str, code: &str) {
    st.queue.push_back(
        Event::default().data(
            json!({
                "error": {
                    "message": message,
                    "type": error_type,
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

fn build_stream(init: StreamFold) -> impl Stream<Item = Result<Event, Infallible>> + Send {
    futures::stream::unfold(init, |mut st| async move {
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return Some((Ok::<_, Infallible>(ev), st));
            }
            if st.finished {
                return None;
            }
            let Some(ev) = st.inner.next().await else {
                push_error(
                    &mut st,
                    "Generation ended unexpectedly.",
                    "upstream_error",
                    "upstream_failed",
                );
                continue;
            };
            match ev {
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
                GuardedEvent::InvalidSignature(_) => {}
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
                    if let Some(sig) = d.thought_signature {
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
                    st.input_tokens = input_tokens;
                    st.output_tokens = output_tokens;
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
                    push_error(
                        &mut st,
                        "Output guardrail check failed.",
                        "server_error",
                        "guardrail_error",
                    );
                }
                GuardedEvent::StreamError(code) => {
                    push_error(&mut st, "Generation failed.", "upstream_error", code);
                }
            }
        }
    })
}

pub(super) fn stream_chat_response(p: StreamParams) -> Response {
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
            abort: Some(p.abort),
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
        input_tokens: None,
        output_tokens: None,
        breakdown: TokenBreakdown::default(),
    };
    crate::sse::response(build_stream(init))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    async fn collect_payloads(events: Vec<GuardedEvent>) -> Vec<String> {
        let fold = StreamFold {
            inner: Box::pin(futures::stream::iter(events)),
            queue: VecDeque::new(),
            id: "chatcmpl-test".to_owned(),
            model: "m1".to_owned(),
            created: 1_700_000_000,
            include_usage: false,
            role_sent: false,
            saw_tool_calls: false,
            finished: false,
            input_tokens: None,
            output_tokens: None,
            breakdown: TokenBreakdown::default(),
        };
        let resp = crate::sse::response(build_stream(fold));
        let raw = to_bytes(resp.into_body(), 64 * 1024).await.expect("sse bytes");
        let text = String::from_utf8(raw.to_vec()).expect("utf8 sse");
        text.lines()
            .filter_map(|line| {
                line.strip_prefix("data:")
                    .map(|rest| rest.strip_prefix(' ').unwrap_or(rest).to_owned())
            })
            .collect()
    }

    #[tokio::test]
    async fn immediate_eof_emits_error_and_done_without_role_chunk() {
        let payloads = collect_payloads(Vec::new()).await;
        assert_eq!(payloads.len(), 2, "{payloads:?}");
        let err: serde_json::Value = serde_json::from_str(&payloads[0]).expect("error json");
        assert_eq!(
            err,
            json!({
                "error": {
                    "message": "Generation ended unexpectedly.",
                    "type": "upstream_error",
                    "param": null,
                    "code": "upstream_failed",
                }
            })
        );
        assert_eq!(payloads[1], "[DONE]");
    }

    #[tokio::test]
    async fn partial_delta_then_eof_emits_role_delta_error_and_done() {
        let payloads = collect_payloads(vec![GuardedEvent::Delta("hello".to_owned())]).await;
        assert_eq!(payloads.len(), 4, "{payloads:?}");
        let role: serde_json::Value = serde_json::from_str(&payloads[0]).expect("role chunk");
        assert_eq!(role["choices"][0]["delta"]["role"], "assistant");
        let delta: serde_json::Value = serde_json::from_str(&payloads[1]).expect("delta chunk");
        assert_eq!(delta["choices"][0]["delta"]["content"], "hello");
        let err: serde_json::Value = serde_json::from_str(&payloads[2]).expect("error json");
        assert_eq!(err["error"]["type"], "upstream_error");
        assert_eq!(err["error"]["code"], "upstream_failed");
        assert_eq!(err["error"]["message"], "Generation ended unexpectedly.");
        assert!(err["error"]["param"].is_null());
        assert_eq!(payloads[3], "[DONE]");
    }

    #[tokio::test]
    async fn normal_completion_emits_finish_chunk_and_done_without_error() {
        let payloads = collect_payloads(vec![
            GuardedEvent::Delta("ok".to_owned()),
            GuardedEvent::Done {
                finish_reason: Some("stop"),
                native: None,
            },
        ])
        .await;
        assert_eq!(payloads.len(), 4, "{payloads:?}");
        let role: serde_json::Value = serde_json::from_str(&payloads[0]).expect("role chunk");
        assert_eq!(role["choices"][0]["delta"]["role"], "assistant");
        let delta: serde_json::Value = serde_json::from_str(&payloads[1]).expect("delta chunk");
        assert_eq!(delta["choices"][0]["delta"]["content"], "ok");
        let finish: serde_json::Value = serde_json::from_str(&payloads[2]).expect("finish chunk");
        assert_eq!(finish["choices"][0]["finish_reason"], "stop");
        assert!(finish.get("error").is_none());
        assert_eq!(payloads[3], "[DONE]");
    }

    #[tokio::test]
    async fn guardrail_error_and_stream_error_emit_exact_error_and_done() {
        let guardrail = collect_payloads(vec![GuardedEvent::GuardrailError]).await;
        assert_eq!(guardrail.len(), 2, "{guardrail:?}");
        let g_err: serde_json::Value = serde_json::from_str(&guardrail[0]).expect("guardrail json");
        assert_eq!(
            g_err,
            json!({
                "error": {
                    "message": "Output guardrail check failed.",
                    "type": "server_error",
                    "param": null,
                    "code": "guardrail_error",
                }
            })
        );
        assert_eq!(guardrail[1], "[DONE]");

        let stream_err = collect_payloads(vec![GuardedEvent::StreamError("overloaded")]).await;
        assert_eq!(stream_err.len(), 2, "{stream_err:?}");
        let s_err: serde_json::Value = serde_json::from_str(&stream_err[0]).expect("stream error json");
        assert_eq!(
            s_err,
            json!({
                "error": {
                    "message": "Generation failed.",
                    "type": "upstream_error",
                    "param": null,
                    "code": "overloaded",
                }
            })
        );
        assert_eq!(stream_err[1], "[DONE]");
    }
}
