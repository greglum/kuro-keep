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
    prepared::GuardCaller,
    runtime::evaluate_output_parts_with_policies,
};
use crate::{
    model::{
        ConsumerAbort, ResponseFormat, StreamAbort, StreamMsg, TokenBreakdown, ToolCall, ToolCallDelta,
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
    pub abort: Option<StreamAbort>,
}

/// Borrowed guardrail evaluation context for buffered JSON/MCP responses.
#[derive(Clone, Copy)]
pub(crate) struct OutputGuardRef<'a> {
    pub db: &'a PgPool,
    pub metrics: &'a ProcessMetrics,
    pub request_id: Uuid,
    pub app_id: &'a str,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub policies: &'a [PolicySpec],
    pub response_format: Option<&'a ResponseFormat>,
    pub abort: Option<&'a StreamAbort>,
}

fn mark_abort(abort: Option<&StreamAbort>, reason: ConsumerAbort) {
    if let Some(a) = abort {
        a.set(reason);
    }
}

fn abort_and_drain(rx: &mut mpsc::Receiver<StreamMsg>, abort: Option<&StreamAbort>, reason: ConsumerAbort) {
    mark_abort(abort, reason);
    rx.close();
    while rx.try_recv().is_ok() {}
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

type EvalResult = Result<Result<(String, Vec<ToolCall>), String>, ApiError>;

fn guard_ref(ctx: &OutputGuardCtx) -> OutputGuardRef<'_> {
    OutputGuardRef {
        db: &ctx.db,
        metrics: &ctx.metrics,
        request_id: ctx.request_id,
        app_id: &ctx.app_id,
        principal_id: ctx.principal_id,
        api_key_id: ctx.api_key_id,
        policies: &ctx.policies,
        response_format: ctx.response_format.as_ref(),
        abort: ctx.abort.as_ref(),
    }
}

async fn evaluate_and_mark(guard: OutputGuardRef<'_>, text: &str, tool_calls: &[ToolCall]) -> EvalResult {
    let res = evaluate_text_and_tools(guard, text, tool_calls).await;
    match &res {
        Ok(Err(_)) => mark_abort(guard.abort, ConsumerAbort::ContentFilter),
        Err(_) => mark_abort(guard.abort, ConsumerAbort::GuardrailError),
        Ok(Ok(_)) => {}
    }
    res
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
        GuardCaller {
            request_id: guard.request_id,
            app_id: guard.app_id,
            principal_id: guard.principal_id,
            api_key_id: guard.api_key_id,
        },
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
        evaluated: Option<EvalResult>,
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
        evaluated: None,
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
                        mark_abort(st.ctx.abort.as_ref(), ConsumerAbort::ContentFilter);
                        st.queue.push_back(GuardedEvent::BufferLimitExceeded);
                        st.finished = true;
                        st.rx = None;
                    } else {
                        st.evaluated = None;
                        st.buffered_bytes = st.buffered_bytes.saturating_add(text.len());
                        st.accumulated.push_str(&text);
                    }
                }
                StreamMsg::ToolCallDelta(delta) => {
                    if delta.index >= MAX_TOOLS {
                        mark_abort(st.ctx.abort.as_ref(), ConsumerAbort::UpstreamFailed);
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
                            mark_abort(st.ctx.abort.as_ref(), ConsumerAbort::ContentFilter);
                            st.queue.push_back(GuardedEvent::BufferLimitExceeded);
                            st.finished = true;
                            st.rx = None;
                        } else {
                            st.evaluated = None;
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
                        let res = match st.evaluated.take() {
                            Some(res) => res,
                            None => {
                                evaluate_and_mark(guard_ref(&st.ctx), &st.accumulated, &st.accumulated_tools)
                                    .await
                            }
                        };
                        match res {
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
                StreamMsg::Drain(ack) => {
                    if !st.ctx.policies.is_empty() && st.evaluated.is_none() {
                        st.evaluated = Some(
                            evaluate_and_mark(guard_ref(&st.ctx), &st.accumulated, &st.accumulated_tools)
                                .await,
                        );
                    }
                    let _ = ack.send(());
                }
                StreamMsg::Error { code, .. } => {
                    st.evaluated = None;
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
    let mut evaluated: Option<EvalResult> = None;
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
                    abort_and_drain(rx, guard.abort, ConsumerAbort::ContentFilter);
                    return CollectedOutput::BufferLimitExceeded;
                }
                evaluated = None;
                buffered_bytes = buffered_bytes.saturating_add(text.len());
                content.push_str(&text);
            }
            StreamMsg::ToolCallDelta(delta) => {
                if delta.index >= MAX_TOOLS {
                    abort_and_drain(rx, guard.abort, ConsumerAbort::UpstreamFailed);
                    return CollectedOutput::StreamError("upstream_failed");
                }
                let bytes = delta_byte_len(&delta);
                if (!guard.policies.is_empty() && buffered_bytes.saturating_add(bytes) > MAX_EVAL_BYTES)
                    || !merge_tool_delta(&mut tool_calls, &delta)
                {
                    abort_and_drain(rx, guard.abort, ConsumerAbort::ContentFilter);
                    return CollectedOutput::BufferLimitExceeded;
                }
                evaluated = None;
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
                let res = match evaluated.take() {
                    Some(res) => res,
                    None => evaluate_and_mark(guard, &content, &tool_calls).await,
                };
                return match res {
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
            StreamMsg::Drain(ack) => {
                if !guard.policies.is_empty() && evaluated.is_none() {
                    evaluated = Some(evaluate_and_mark(guard, &content, &tool_calls).await);
                }
                let _ = ack.send(());
            }
            StreamMsg::Error { code, .. } => return CollectedOutput::StreamError(code),
        }
    }
}

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;
