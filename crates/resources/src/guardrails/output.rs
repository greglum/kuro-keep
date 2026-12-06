//! Transport-neutral bounded output-guardrail buffering and evaluation shared across
//! app SSE, OpenAI SSE, OpenAI JSON, and MCP `model__*` responses (text deltas and tool calls).

use std::{collections::VecDeque, sync::Arc};

use futures::Stream;
use kernel::ApiError;
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    engine::{MAX_EVAL_BYTES, PolicySpec},
    runtime::evaluate_output_parts_with_policies,
};
use crate::{
    model::{
        ResponseFormat, StreamMsg, TokenBreakdown, ToolCall, ToolCallDelta,
        tools::{MAX_TOOLS, invalidate_signature, merge_tool_delta},
    },
    process_metrics::ProcessMetrics,
};

/// Owned guardrail evaluation context for streaming responses.
pub(crate) struct OutputGuardCtx {
    pub db: PgPool,
    pub metrics: Arc<ProcessMetrics>,
    pub request_id: Uuid,
    pub app_id: String,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub policies: Arc<[PolicySpec]>,
    pub response_format: Option<ResponseFormat>,
}

/// Borrowed guardrail evaluation context for buffered JSON/MCP responses.
pub(crate) struct OutputGuardRef<'a> {
    pub db: &'a PgPool,
    pub metrics: &'a ProcessMetrics,
    pub request_id: Uuid,
    pub app_id: &'a str,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub policies: &'a [PolicySpec],
    pub response_format: Option<&'a ResponseFormat>,
}

/// Transport-neutral event emitted by [`guard_stream`] after applying any output policies.
pub(crate) enum GuardedEvent {
    Start(Value),
    Delta(String),
    ToolCallDelta(ToolCallDelta),
    InvalidSignature(usize),
    Usage {
        usage_json: Value,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        breakdown: TokenBreakdown,
    },
    Done {
        finish_reason: Option<&'static str>,
        native: Option<Value>,
    },
    Blocked(String),
    BufferLimitExceeded,
    GuardrailError,
    StreamError(&'static str),
}

/// Result of draining a complete model stream through output guardrails.
pub(crate) enum CollectedOutput {
    Ok {
        content: String,
        tool_calls: Vec<ToolCall>,
        finish_reason: Option<&'static str>,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        breakdown: TokenBreakdown,
    },
    Blocked(String),
    BufferLimitExceeded,
    StreamError(&'static str),
    UnexpectedEof,
    GuardrailError(ApiError),
}

fn delta_byte_len(d: &ToolCallDelta) -> usize {
    d.id.as_ref()
        .map_or(0, String::len)
        .saturating_add(d.name.as_ref().map_or(0, String::len))
        .saturating_add(d.arguments_delta.len())
        .saturating_add(d.thought_signature.as_ref().map_or(0, String::len))
}

async fn evaluate_text_and_tools(
    guard: OutputGuardRef<'_>,
    text: &str,
    tool_calls: &[ToolCall],
) -> Result<Result<(String, Vec<ToolCall>), String>, ApiError> {
    let compacted: Vec<ToolCall> = tool_calls
        .iter()
        .filter(|tc| !tc.id.is_empty() || !tc.name.is_empty() || !tc.arguments.is_empty())
        .cloned()
        .map(|mut tc| {
            tc.thought_signature = tc.thought_signature.filter(|s| !s.is_empty());
            tc
        })
        .collect();
    evaluate_output_parts_with_policies(
        guard.db,
        guard.metrics,
        guard.request_id,
        guard.app_id,
        guard.principal_id,
        guard.api_key_id,
        guard.policies,
        text,
        &compacted,
        guard.response_format,
    )
    .await
}

/// Apply bounded output-guardrail buffering and evaluation to a `StreamMsg` stream.
/// When `ctx.policies` is empty, text and tool deltas pass through immediately with zero buffering.
pub(crate) fn guard_stream(
    rx: mpsc::Receiver<StreamMsg>,
    pending: VecDeque<StreamMsg>,
    ctx: OutputGuardCtx,
) -> impl Stream<Item = GuardedEvent> {
    struct Fold {
        rx: Option<mpsc::Receiver<StreamMsg>>,
        pending: VecDeque<StreamMsg>,
        queue: VecDeque<GuardedEvent>,
        held_usage: Option<GuardedEvent>,
        accumulated: String,
        accumulated_tools: Vec<ToolCall>,
        buffered_bytes: usize,
        ctx: OutputGuardCtx,
        finished: bool,
    }
    let init = Fold {
        rx: Some(rx),
        pending,
        queue: VecDeque::new(),
        held_usage: None,
        accumulated: String::new(),
        accumulated_tools: Vec::new(),
        buffered_bytes: 0,
        ctx,
        finished: false,
    };
    futures::stream::unfold(init, |mut st| async move {
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return Some((ev, st));
            }
            if st.finished {
                return None;
            }
            let msg = match st.pending.pop_front() {
                Some(m) => m,
                None => st.rx.as_mut()?.recv().await?,
            };
            match msg {
                StreamMsg::Start(v) => st.queue.push_back(GuardedEvent::Start(v)),
                StreamMsg::Delta(text) => {
                    if st.ctx.policies.is_empty() {
                        st.queue.push_back(GuardedEvent::Delta(text));
                    } else if st.buffered_bytes.saturating_add(text.len()) > MAX_EVAL_BYTES {
                        st.queue.push_back(GuardedEvent::BufferLimitExceeded);
                        st.finished = true;
                        st.rx = None;
                    } else {
                        st.buffered_bytes = st.buffered_bytes.saturating_add(text.len());
                        st.accumulated.push_str(&text);
                    }
                }
                StreamMsg::ToolCallDelta(delta) => {
                    if delta.index >= MAX_TOOLS {
                        st.queue.push_back(GuardedEvent::StreamError("upstream_failed"));
                        st.finished = true;
                        st.rx = None;
                    } else if st.ctx.policies.is_empty() {
                        st.queue.push_back(GuardedEvent::ToolCallDelta(delta));
                    } else {
                        let bytes = delta_byte_len(&delta);
                        if st.buffered_bytes.saturating_add(bytes) > MAX_EVAL_BYTES
                            || !merge_tool_delta(&mut st.accumulated_tools, &delta)
                        {
                            st.queue.push_back(GuardedEvent::BufferLimitExceeded);
                            st.finished = true;
                            st.rx = None;
                        } else {
                            st.buffered_bytes = st.buffered_bytes.saturating_add(bytes);
                        }
                    }
                }
                StreamMsg::InvalidSignature(index) => {
                    if st.ctx.policies.is_empty() {
                        st.queue.push_back(GuardedEvent::InvalidSignature(index));
                    } else {
                        invalidate_signature(&mut st.accumulated_tools, index);
                    }
                }
                StreamMsg::Usage {
                    usage_json,
                    input_tokens,
                    output_tokens,
                    breakdown,
                } => {
                    let ev = GuardedEvent::Usage {
                        usage_json,
                        input_tokens,
                        output_tokens,
                        breakdown,
                    };
                    if st.ctx.policies.is_empty() {
                        st.queue.push_back(ev);
                    } else {
                        st.held_usage = Some(ev);
                    }
                }
                StreamMsg::Done {
                    finish_reason,
                    native,
                } => {
                    if st.ctx.policies.is_empty() {
                        st.queue.push_back(GuardedEvent::Done {
                            finish_reason,
                            native,
                        });
                    } else {
                        let guard = OutputGuardRef {
                            db: &st.ctx.db,
                            metrics: &st.ctx.metrics,
                            request_id: st.ctx.request_id,
                            app_id: &st.ctx.app_id,
                            principal_id: st.ctx.principal_id,
                            api_key_id: st.ctx.api_key_id,
                            policies: &st.ctx.policies,
                            response_format: st.ctx.response_format.as_ref(),
                        };
                        match evaluate_text_and_tools(guard, &st.accumulated, &st.accumulated_tools).await {
                            Ok(Ok((safe, safe_tools))) => {
                                if !safe.is_empty() {
                                    st.queue.push_back(GuardedEvent::Delta(safe));
                                }
                                for (index, tc) in safe_tools.into_iter().enumerate() {
                                    st.queue.push_back(GuardedEvent::ToolCallDelta(ToolCallDelta {
                                        index,
                                        id: (!tc.id.is_empty()).then_some(tc.id),
                                        name: (!tc.name.is_empty()).then_some(tc.name),
                                        arguments_delta: tc.arguments,
                                        thought_signature: tc.thought_signature,
                                    }));
                                }
                                if let Some(u) = st.held_usage.take() {
                                    st.queue.push_back(u);
                                }
                                st.queue.push_back(GuardedEvent::Done {
                                    finish_reason,
                                    native,
                                });
                            }
                            Ok(Err(msg)) => {
                                if let Some(u) = st.held_usage.take() {
                                    st.queue.push_back(u);
                                }
                                st.queue.push_back(GuardedEvent::Blocked(msg));
                            }
                            Err(_) => {
                                if let Some(u) = st.held_usage.take() {
                                    st.queue.push_back(u);
                                }
                                st.queue.push_back(GuardedEvent::GuardrailError);
                            }
                        }
                    }
                    st.finished = true;
                }
                StreamMsg::Error { code, .. } => {
                    if let Some(u) = st.held_usage.take() {
                        st.queue.push_back(u);
                    }
                    st.queue.push_back(GuardedEvent::StreamError(code));
                    st.finished = true;
                }
            }
        }
    })
}

/// Drain a model stream completely into a single guarded response (used by OpenAI JSON and MCP).
pub(crate) async fn collect_guarded_stream(
    rx: &mut mpsc::Receiver<StreamMsg>,
    pending: &mut VecDeque<StreamMsg>,
    guard: OutputGuardRef<'_>,
) -> CollectedOutput {
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    let mut buffered_bytes = 0usize;
    let mut input_tokens = None;
    let mut output_tokens = None;
    let mut breakdown = TokenBreakdown::default();
    loop {
        let next_msg = match pending.pop_front() {
            Some(m) => Some(m),
            None => rx.recv().await,
        };
        let Some(msg) = next_msg else {
            return CollectedOutput::UnexpectedEof;
        };
        match msg {
            StreamMsg::Start(_) => {}
            StreamMsg::Delta(text) => {
                if !guard.policies.is_empty() && buffered_bytes.saturating_add(text.len()) > MAX_EVAL_BYTES {
                    return CollectedOutput::BufferLimitExceeded;
                }
                buffered_bytes = buffered_bytes.saturating_add(text.len());
                content.push_str(&text);
            }
            StreamMsg::ToolCallDelta(delta) => {
                if delta.index >= MAX_TOOLS {
                    return CollectedOutput::StreamError("upstream_failed");
                }
                let bytes = delta_byte_len(&delta);
                if (!guard.policies.is_empty() && buffered_bytes.saturating_add(bytes) > MAX_EVAL_BYTES)
                    || !merge_tool_delta(&mut tool_calls, &delta)
                {
                    return CollectedOutput::BufferLimitExceeded;
                }
                buffered_bytes = buffered_bytes.saturating_add(bytes);
            }
            StreamMsg::InvalidSignature(index) => invalidate_signature(&mut tool_calls, index),
            StreamMsg::Usage {
                input_tokens: i,
                output_tokens: o,
                breakdown: b,
                ..
            } => {
                input_tokens = i;
                output_tokens = o;
                breakdown = b;
            }
            StreamMsg::Done { finish_reason, .. } => {
                return match evaluate_text_and_tools(guard, &content, &tool_calls).await {
                    Ok(Ok((safe, safe_tools))) => CollectedOutput::Ok {
                        content: safe,
                        tool_calls: safe_tools,
                        finish_reason,
                        input_tokens,
                        output_tokens,
                        breakdown,
                    },
                    Ok(Err(msg)) => CollectedOutput::Blocked(msg),
                    Err(e) => CollectedOutput::GuardrailError(e),
                };
            }
            StreamMsg::Error { code, .. } => return CollectedOutput::StreamError(code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn collected_output_preserves_missing_usage() {
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("lazy pool");
        let guard = OutputGuardRef {
            db: &db,
            metrics: &ProcessMetrics::new(),
            request_id: Uuid::nil(),
            app_id: "app",
            principal_id: Uuid::nil(),
            api_key_id: None,
            policies: &[],
            response_format: None,
        };
        let (_, mut rx) = mpsc::channel(1);
        let mut pending = VecDeque::from([
            StreamMsg::Usage {
                usage_json: Value::Null,
                input_tokens: None,
                output_tokens: None,
                breakdown: TokenBreakdown::default(),
            },
            StreamMsg::Done {
                finish_reason: Some("stop"),
                native: None,
            },
        ]);
        assert!(matches!(
            collect_guarded_stream(&mut rx, &mut pending, guard).await,
            CollectedOutput::Ok {
                input_tokens: None,
                output_tokens: None,
                ..
            }
        ));
    }
}
