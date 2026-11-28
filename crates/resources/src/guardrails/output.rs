//! Transport-neutral bounded output-guardrail buffering and evaluation shared across
//! app SSE, OpenAI SSE, OpenAI JSON, and MCP `model__*` responses.

use std::collections::VecDeque;

use futures::Stream;
use kernel::ApiError;
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    engine::{MAX_EVAL_BYTES, PolicySpec},
    runtime::{OutputVerdict, evaluate_output_with_policies},
};
use crate::model::StreamMsg;

/// Owned guardrail evaluation context for streaming responses.
pub(crate) struct OutputGuardCtx {
    pub db: PgPool,
    pub request_id: Uuid,
    pub app_id: String,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub policies: Vec<PolicySpec>,
}

/// Borrowed guardrail evaluation context for buffered JSON/MCP responses.
pub(crate) struct OutputGuardRef<'a> {
    pub db: &'a PgPool,
    pub request_id: Uuid,
    pub app_id: &'a str,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub policies: &'a [PolicySpec],
}

/// Transport-neutral event emitted by [`guard_stream`] after applying any output policies.
pub(crate) enum GuardedEvent {
    Start(Value),
    Delta(String),
    Usage {
        usage_json: Value,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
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
        finish_reason: Option<&'static str>,
        input_tokens: i64,
        output_tokens: i64,
    },
    Blocked(String),
    BufferLimitExceeded,
    StreamError(&'static str),
    UnexpectedEof,
    GuardrailError(ApiError),
}

/// Apply bounded output-guardrail buffering and evaluation to a `StreamMsg` stream.
/// When `ctx.policies` is empty, deltas pass through immediately with zero buffering.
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
        ctx: OutputGuardCtx,
        finished: bool,
    }
    let init = Fold {
        rx: Some(rx),
        pending,
        queue: VecDeque::new(),
        held_usage: None,
        accumulated: String::new(),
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
                    } else if st.accumulated.len().saturating_add(text.len()) > MAX_EVAL_BYTES {
                        st.queue.push_back(GuardedEvent::BufferLimitExceeded);
                        st.finished = true;
                        st.rx = None;
                    } else {
                        st.accumulated.push_str(&text);
                    }
                }
                StreamMsg::Usage {
                    usage_json,
                    input_tokens,
                    output_tokens,
                } => {
                    let ev = GuardedEvent::Usage {
                        usage_json,
                        input_tokens,
                        output_tokens,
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
                        match evaluate_output_with_policies(
                            &st.ctx.db,
                            st.ctx.request_id,
                            &st.ctx.app_id,
                            st.ctx.principal_id,
                            st.ctx.api_key_id,
                            &st.ctx.policies,
                            &st.accumulated,
                        )
                        .await
                        {
                            Ok(OutputVerdict::Allow(safe)) => {
                                if !safe.is_empty() {
                                    st.queue.push_back(GuardedEvent::Delta(safe));
                                }
                                if let Some(u) = st.held_usage.take() {
                                    st.queue.push_back(u);
                                }
                                st.queue.push_back(GuardedEvent::Done {
                                    finish_reason,
                                    native,
                                });
                            }
                            Ok(OutputVerdict::Block(msg)) => {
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
    let mut input_tokens = 0i64;
    let mut output_tokens = 0i64;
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
                if !guard.policies.is_empty() && content.len().saturating_add(text.len()) > MAX_EVAL_BYTES {
                    return CollectedOutput::BufferLimitExceeded;
                }
                content.push_str(&text);
            }
            StreamMsg::Usage {
                input_tokens: i,
                output_tokens: o,
                ..
            } => {
                input_tokens = i.unwrap_or(0);
                output_tokens = o.unwrap_or(0);
            }
            StreamMsg::Done { finish_reason, .. } => {
                return match evaluate_output_with_policies(
                    guard.db,
                    guard.request_id,
                    guard.app_id,
                    guard.principal_id,
                    guard.api_key_id,
                    guard.policies,
                    &content,
                )
                .await
                {
                    Ok(OutputVerdict::Allow(safe)) => CollectedOutput::Ok {
                        content: safe,
                        finish_reason,
                        input_tokens,
                        output_tokens,
                    },
                    Ok(OutputVerdict::Block(msg)) => CollectedOutput::Blocked(msg),
                    Err(e) => CollectedOutput::GuardrailError(e),
                };
            }
            StreamMsg::Error { code, .. } => return CollectedOutput::StreamError(code),
        }
    }
}
