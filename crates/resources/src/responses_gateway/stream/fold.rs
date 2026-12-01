use std::{
    collections::{HashSet, VecDeque},
    pin::Pin,
};

use axum::response::sse::Event;
use futures::Stream;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::super::wire::{ResponseMeta, build_function_call_item, build_message_item};
use crate::{
    guardrails::output::GuardedEvent,
    model::{TokenBreakdown, tools::generated_id},
};

pub(super) struct StreamToolItem {
    pub(super) output_index: usize,
    pub(super) item_id: String,
    pub(super) call_id: String,
    pub(super) name: String,
    pub(super) arguments: String,
    pub(super) thought_signature: Option<String>,
}

impl StreamToolItem {
    pub(super) fn to_item(&self) -> Value {
        build_function_call_item(
            &self.item_id,
            &self.call_id,
            &self.name,
            &self.arguments,
            self.thought_signature.as_deref(),
        )
    }
}

pub(super) struct MessageItem {
    pub(super) output_index: usize,
    pub(super) item_id: String,
    pub(super) text: String,
}

pub(super) struct StreamFold {
    pub(super) inner: Pin<Box<dyn Stream<Item = GuardedEvent> + Send>>,
    pub(super) db: PgPool,
    pub(super) meta: Option<ResponseMeta>,
    pub(super) in_progress_snapshot: Value,
    pub(super) queue: VecDeque<Event>,
    pub(super) next_seq: u64,
    pub(super) next_output_index: usize,
    pub(super) active_msg: Option<MessageItem>,
    pub(super) completed_msgs: Vec<MessageItem>,
    pub(super) tool_items: Vec<Option<StreamToolItem>>,
    pub(super) early_invalid_signatures: HashSet<usize>,
    pub(super) input_tokens: i64,
    pub(super) output_tokens: i64,
    pub(super) breakdown: TokenBreakdown,
    pub(super) finished: bool,
}

fn openai_failed_code(code: &str) -> &'static str {
    match code {
        "overloaded" | "rate_limit_exceeded" => "rate_limit_exceeded",
        "content_filter" | "guardrail" => "content_filter",
        "forbidden" => "invalid_request_error",
        "not_found" => "previous_response_not_found",
        "invalid_prompt" => "invalid_prompt",
        _ => "server_error",
    }
}

pub(super) fn push_sse(queue: &mut VecDeque<Event>, next_seq: &mut u64, event_type: &str, mut body: Value) {
    let seq = *next_seq;
    *next_seq = next_seq.saturating_add(1);
    body["type"] = json!(event_type);
    body["sequence_number"] = json!(seq);
    queue.push_back(Event::default().event(event_type).data(body.to_string()));
}

pub(super) fn open_message_item(st: &mut StreamFold) {
    if st.active_msg.is_some() {
        return;
    }
    let output_index = st.next_output_index;
    st.next_output_index += 1;
    let item_id = generated_id("msg", Uuid::now_v7());
    push_sse(
        &mut st.queue,
        &mut st.next_seq,
        "response.output_item.added",
        json!({
            "output_index": output_index,
            "item": { "id": item_id, "type": "message", "status": "in_progress", "role": "assistant", "content": [] },
        }),
    );
    push_sse(
        &mut st.queue,
        &mut st.next_seq,
        "response.content_part.added",
        json!({
            "item_id": item_id,
            "output_index": output_index,
            "content_index": 0,
            "part": { "type": "output_text", "text": "", "annotations": [] },
        }),
    );
    st.active_msg = Some(MessageItem {
        output_index,
        item_id,
        text: String::new(),
    });
}

pub(super) fn close_message_item(st: &mut StreamFold) {
    let Some(msg) = st.active_msg.take() else {
        return;
    };
    push_sse(
        &mut st.queue,
        &mut st.next_seq,
        "response.output_text.done",
        json!({ "item_id": msg.item_id, "output_index": msg.output_index, "content_index": 0, "text": msg.text }),
    );
    push_sse(
        &mut st.queue,
        &mut st.next_seq,
        "response.content_part.done",
        json!({
            "item_id": msg.item_id,
            "output_index": msg.output_index,
            "content_index": 0,
            "part": { "type": "output_text", "text": msg.text, "annotations": [] },
        }),
    );
    push_sse(
        &mut st.queue,
        &mut st.next_seq,
        "response.output_item.done",
        json!({ "output_index": msg.output_index, "item": build_message_item(&msg.item_id, &msg.text) }),
    );
    st.completed_msgs.push(msg);
}

pub(super) fn collect_ordered_outputs(st: &StreamFold) -> Vec<Value> {
    let mut indexed: Vec<(usize, Value)> = Vec::new();
    for msg in &st.completed_msgs {
        indexed.push((msg.output_index, build_message_item(&msg.item_id, &msg.text)));
    }
    if let Some(msg) = &st.active_msg {
        indexed.push((msg.output_index, build_message_item(&msg.item_id, &msg.text)));
    }
    for tc in st.tool_items.iter().flatten() {
        indexed.push((tc.output_index, tc.to_item()));
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    indexed.into_iter().map(|(_, v)| v).collect()
}

pub(super) fn push_failed(st: &mut StreamFold, code: &str, message: &str) {
    let err_obj = json!({ "code": openai_failed_code(code), "message": message });
    let partial_outputs = Value::Array(collect_ordered_outputs(st));
    let resp_json = match st.meta.take() {
        Some(meta) => meta.to_json("failed", partial_outputs, None, None, Some(err_obj)),
        None => {
            let mut snap = st.in_progress_snapshot.clone();
            snap["status"] = json!("failed");
            snap["output"] = partial_outputs;
            snap["usage"] = Value::Null;
            snap["error"] = err_obj;
            snap
        }
    };
    push_sse(
        &mut st.queue,
        &mut st.next_seq,
        "response.failed",
        json!({ "response": resp_json }),
    );
    st.finished = true;
}
