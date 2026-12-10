//! Streaming SSE response builder for `POST /v1/messages`, wrapping
//! `guardrails::output::guard_stream` and emitting Anthropic-named events.

use std::{collections::VecDeque, convert::Infallible, pin::Pin, sync::Arc};

use axum::response::{Response, sse::Event};
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    guardrails::{
        engine::PolicySpec,
        output::{GuardedEvent, OutputGuardCtx, guard_stream},
    },
    model::{ConsumerAbort, ResponseFormat, StreamAbort, StreamMsg, TokenBreakdown, tools::MAX_TOOLS},
    openai_gateway::stream::error_from_stream_code,
    process_metrics::ProcessMetrics,
    sse::event as sse_event,
};

pub(super) fn map_stop_reason(reason: Option<&'static str>, saw_tool_calls: bool) -> &'static str {
    if saw_tool_calls && matches!(reason, None | Some("stop")) {
        return "tool_use";
    }
    match reason {
        Some("length") => "max_tokens",
        Some("tool_use" | "tool_calls") => "tool_use",
        Some("content_filter") => "refusal",
        _ => "end_turn",
    }
}

/// `input_tokens` in is the internal total. Anthropic's wire `input_tokens` is the uncached part,
/// so clients can add the cache counts to it.
pub(super) fn anthropic_usage_json(
    input_tokens: i64,
    output_tokens: i64,
    breakdown: TokenBreakdown,
) -> Value {
    let input = input_tokens.max(0);
    let output = output_tokens.max(0);
    let clamped = breakdown.clamp_to_totals(input, output);
    let mut usage = json!({
        "input_tokens": input - clamped.cache_write.unwrap_or(0) - clamped.cache_read.unwrap_or(0),
        "output_tokens": output,
    });
    if let Some(cache_write) = clamped.cache_write {
        usage["cache_creation_input_tokens"] = json!(cache_write);
    }
    if let Some(cache_read) = clamped.cache_read {
        usage["cache_read_input_tokens"] = json!(cache_read);
    }
    usage
}

fn sse_error_event(err_type: &str, message: &str) -> Event {
    sse_event(
        "error",
        json!({
            "type": "error",
            "error": {
                "type": err_type,
                "message": message,
            }
        }),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveBlock {
    Text { block_index: usize },
    Tool { block_index: usize, tool_index: usize },
}

struct ToolBlockState {
    id: String,
    name: String,
    buffered_args: String,
    started: bool,
    closed: bool,
}

impl ToolBlockState {
    fn has_header(&self) -> bool {
        !self.id.is_empty() && !self.name.is_empty()
    }
}

pub(super) struct StreamParams {
    pub rx: mpsc::Receiver<StreamMsg>,
    pub pending: VecDeque<StreamMsg>,
    pub id: String,
    pub model: String,
    pub input_tokens: i64,
    pub db: PgPool,
    pub metrics: Arc<ProcessMetrics>,
    pub request_id: Uuid,
    pub app_id: String,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub output_policies: std::sync::Arc<[PolicySpec]>,
    pub response_format: Option<ResponseFormat>,
    pub abort: StreamAbort,
}

struct StreamFold {
    inner: Option<Pin<Box<dyn Stream<Item = GuardedEvent> + Send>>>,
    abort: StreamAbort,
    queue: VecDeque<Event>,
    id: String,
    model: String,
    initial_input_tokens: i64,
    started: bool,
    active_block: Option<ActiveBlock>,
    tool_blocks: Vec<Option<ToolBlockState>>,
    next_block_index: usize,
    saw_tool_calls: bool,
    finished: bool,
    input_tokens: i64,
    output_tokens: i64,
    breakdown: TokenBreakdown,
}

impl StreamFold {
    fn ensure_started(&mut self) {
        if !self.started {
            self.started = true;
            self.queue.push_back(sse_event(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": self.id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.model,
                        "content": [],
                        "stop_reason": Value::Null,
                        "stop_sequence": Value::Null,
                        "usage": { "input_tokens": self.initial_input_tokens, "output_tokens": 0 },
                    }
                }),
            ));
        }
    }

    fn close_active_block(&mut self) {
        if let Some(block) = self.active_block.take() {
            let idx = match block {
                ActiveBlock::Text { block_index } => block_index,
                ActiveBlock::Tool {
                    block_index,
                    tool_index,
                } => {
                    if let Some(Some(slot)) = self.tool_blocks.get_mut(tool_index) {
                        slot.closed = true;
                    }
                    block_index
                }
            };
            self.queue.push_back(sse_event(
                "content_block_stop",
                json!({
                    "type": "content_block_stop",
                    "index": idx,
                }),
            ));
            self.next_block_index = idx.saturating_add(1);
        }
    }

    fn emit_tool_delta(queue: &mut VecDeque<Event>, block_index: usize, args: &str) {
        if !args.is_empty() {
            queue.push_back(sse_event(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": block_index,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": args,
                    }
                }),
            ));
        }
    }

    fn flush_buffered_tools(&mut self) -> bool {
        self.close_active_block();
        if self
            .tool_blocks
            .iter()
            .flatten()
            .any(|slot| !slot.started && !slot.has_header())
        {
            self.abort.set(ConsumerAbort::UpstreamFailed);
            self.push_error("api_error", "Tool call missing required id or name.");
            return false;
        }
        for tool_idx in 0..self.tool_blocks.len() {
            let Some(slot) = self.tool_blocks[tool_idx].as_mut() else {
                continue;
            };
            if slot.started {
                continue;
            }
            slot.started = true;
            slot.closed = true;
            let block_index = self.next_block_index;
            self.next_block_index = block_index.saturating_add(1);
            self.queue.push_back(sse_event(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": block_index,
                    "content_block": {
                        "type": "tool_use",
                        "id": slot.id,
                        "name": slot.name,
                        "input": {},
                    }
                }),
            ));
            let args = std::mem::take(&mut slot.buffered_args);
            Self::emit_tool_delta(&mut self.queue, block_index, &args);
            self.queue.push_back(sse_event(
                "content_block_stop",
                json!({
                    "type": "content_block_stop",
                    "index": block_index,
                }),
            ));
        }
        true
    }

    fn push_text_delta(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        self.ensure_started();
        let block_index = match self.active_block {
            Some(ActiveBlock::Text { block_index }) => block_index,
            _ => {
                if !self.flush_buffered_tools() {
                    return;
                }
                let block_index = self.next_block_index;
                self.active_block = Some(ActiveBlock::Text { block_index });
                self.queue.push_back(sse_event(
                    "content_block_start",
                    json!({
                        "type": "content_block_start",
                        "index": block_index,
                        "content_block": {
                            "type": "text",
                            "text": "",
                        }
                    }),
                ));
                block_index
            }
        };
        self.queue.push_back(sse_event(
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": block_index,
                "delta": {
                    "type": "text_delta",
                    "text": text,
                }
            }),
        ));
    }

    fn push_tool_delta(&mut self, d: crate::model::ToolCallDelta) {
        self.ensure_started();
        self.saw_tool_calls = true;
        if d.index >= MAX_TOOLS {
            self.abort.set(ConsumerAbort::UpstreamFailed);
            self.push_error("invalid_request_error", "Tool call index exceeded maximum.");
            return;
        }
        if self.tool_blocks.len() <= d.index {
            self.tool_blocks.resize_with(d.index + 1, || None);
        }
        let slot = self.tool_blocks[d.index].get_or_insert_with(|| ToolBlockState {
            id: String::new(),
            name: String::new(),
            buffered_args: String::new(),
            started: false,
            closed: false,
        });
        if slot.id.is_empty()
            && let Some(id) = d.id
            && !id.is_empty()
        {
            slot.id = id;
        }
        if slot.name.is_empty()
            && let Some(name) = d.name
            && !name.is_empty()
        {
            slot.name = name;
        }
        if slot.closed {
            self.abort.set(ConsumerAbort::UpstreamFailed);
            self.push_error("api_error", "Tool call resumed after its content block closed.");
            return;
        }
        if !slot.has_header() {
            if !d.arguments_delta.is_empty() {
                slot.buffered_args.push_str(&d.arguments_delta);
            }
            if matches!(self.active_block, Some(ActiveBlock::Text { .. })) {
                self.close_active_block();
            }
            return;
        }

        match self.active_block {
            Some(ActiveBlock::Tool {
                block_index,
                tool_index,
            }) if tool_index == d.index => {
                Self::emit_tool_delta(&mut self.queue, block_index, &d.arguments_delta);
            }
            Some(ActiveBlock::Tool { .. }) => {
                if !d.arguments_delta.is_empty() {
                    slot.buffered_args.push_str(&d.arguments_delta);
                }
            }
            Some(ActiveBlock::Text { .. }) | None => {
                self.close_active_block();
                let block_index = self.next_block_index;
                self.active_block = Some(ActiveBlock::Tool {
                    block_index,
                    tool_index: d.index,
                });
                if let Some(slot) = self.tool_blocks[d.index].as_mut() {
                    slot.started = true;
                    self.queue.push_back(sse_event(
                        "content_block_start",
                        json!({
                            "type": "content_block_start",
                            "index": block_index,
                            "content_block": {
                                "type": "tool_use",
                                "id": slot.id,
                                "name": slot.name,
                                "input": {},
                            }
                        }),
                    ));
                    let buffered = std::mem::take(&mut slot.buffered_args);
                    Self::emit_tool_delta(&mut self.queue, block_index, &buffered);
                    Self::emit_tool_delta(&mut self.queue, block_index, &d.arguments_delta);
                }
            }
        }
    }

    fn push_done(&mut self, finish_reason: Option<&'static str>) {
        self.ensure_started();
        if !self.flush_buffered_tools() {
            return;
        }
        let stop_reason = map_stop_reason(finish_reason, self.saw_tool_calls);
        self.queue.push_back(sse_event(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": stop_reason,
                    "stop_sequence": Value::Null,
                },
                "usage": anthropic_usage_json(self.input_tokens, self.output_tokens, self.breakdown),
            }),
        ));
        self.queue
            .push_back(sse_event("message_stop", json!({ "type": "message_stop" })));
        self.finished = true;
    }

    fn push_error(&mut self, err_type: &str, message: &str) {
        self.close_active_block();
        self.queue.push_back(sse_error_event(err_type, message));
        self.finished = true;
        self.inner = None;
    }
}

pub(super) fn stream_messages_response(p: StreamParams) -> Response {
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
            abort: Some(p.abort.clone()),
        },
    ));
    let init = StreamFold {
        inner: Some(inner),
        abort: p.abort,
        queue: VecDeque::new(),
        id: p.id,
        model: p.model,
        initial_input_tokens: p.input_tokens.max(0),
        started: false,
        active_block: None,
        tool_blocks: Vec::new(),
        next_block_index: 0,
        saw_tool_calls: false,
        finished: false,
        input_tokens: p.input_tokens.max(0),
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
            let inner = st.inner.as_mut()?;
            let Some(ev) = inner.next().await else {
                st.push_error("api_error", "Upstream stream ended unexpectedly.");
                continue;
            };
            match ev {
                GuardedEvent::Start(_) => {}
                GuardedEvent::Delta(text) => st.push_text_delta(text),
                GuardedEvent::InvalidSignature(_) => {}
                GuardedEvent::ToolCallDelta(d) => st.push_tool_delta(d),
                GuardedEvent::Usage {
                    input_tokens,
                    output_tokens,
                    breakdown,
                    ..
                } => {
                    if let Some(i) = input_tokens {
                        st.input_tokens = i;
                    }
                    if let Some(o) = output_tokens {
                        st.output_tokens = o;
                    }
                    st.breakdown = breakdown;
                }
                GuardedEvent::Done { finish_reason, .. } => st.push_done(finish_reason),
                GuardedEvent::Blocked(msg) => st.push_error("invalid_request_error", &msg),
                GuardedEvent::BufferLimitExceeded => st.push_error(
                    "invalid_request_error",
                    "Response exceeded guardrail buffer limit.",
                ),
                GuardedEvent::GuardrailError => {
                    st.push_error("api_error", "Output guardrail check failed.");
                }
                GuardedEvent::StreamError(code) => {
                    let (_, err_type, msg) = super::anthropic_error_parts(error_from_stream_code(code));
                    st.push_error(err_type, &msg);
                }
            }
        }
    });
    crate::sse::response(stream)
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
