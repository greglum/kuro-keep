//! Streaming SSE builder for `POST /v1/responses`, emitting named OpenAI Responses events
//! with strictly monotonic `sequence_number` and committing persisted rows before `response.completed`.

use std::{collections::VecDeque, convert::Infallible, pin::Pin, time::Duration};

use axum::{
    http::HeaderValue,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    store,
    wire::{
        ResponseMeta, build_function_call_item, build_message_item, completion_status, responses_usage_json,
    },
};
use crate::{
    guardrails::{
        engine::PolicySpec,
        output::{GuardedEvent, OutputGuardCtx, guard_stream},
    },
    model::{ResponseFormat, StreamMsg, TokenBreakdown, tools::MAX_TOOLS},
    openai_gateway::stream::attach_routing_headers,
    process_metrics::ProcessMetrics,
};

pub(super) struct StreamParams {
    pub rx: mpsc::Receiver<StreamMsg>,
    pub pending: VecDeque<StreamMsg>,
    pub db: PgPool,
    pub metrics: std::sync::Arc<ProcessMetrics>,
    pub output_policies: Vec<PolicySpec>,
    pub response_format: Option<ResponseFormat>,
    pub meta: ResponseMeta,
}

struct StreamToolItem {
    output_index: usize,
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
}

struct MessageItem {
    output_index: usize,
    item_id: String,
    text: String,
}

struct StreamFold {
    inner: Pin<Box<dyn Stream<Item = GuardedEvent> + Send>>,
    db: PgPool,
    meta: Option<ResponseMeta>,
    in_progress_snapshot: Value,
    queue: VecDeque<Event>,
    next_seq: u64,
    next_output_index: usize,
    active_msg: Option<MessageItem>,
    completed_msgs: Vec<MessageItem>,
    tool_items: Vec<Option<StreamToolItem>>,
    input_tokens: i64,
    output_tokens: i64,
    breakdown: TokenBreakdown,
    finished: bool,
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

fn push_sse(queue: &mut VecDeque<Event>, next_seq: &mut u64, event_type: &str, mut body: Value) {
    let seq = *next_seq;
    *next_seq = next_seq.saturating_add(1);
    body["type"] = json!(event_type);
    body["sequence_number"] = json!(seq);
    queue.push_back(Event::default().event(event_type).data(body.to_string()));
}

fn open_message_item(st: &mut StreamFold) {
    if st.active_msg.is_some() {
        return;
    }
    let output_index = st.next_output_index;
    st.next_output_index += 1;
    let item_id = format!("msg_{}", Uuid::now_v7().simple());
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

fn close_message_item(st: &mut StreamFold) {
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

fn collect_ordered_outputs(st: &StreamFold) -> Vec<Value> {
    let mut indexed: Vec<(usize, Value)> = Vec::new();
    for msg in &st.completed_msgs {
        indexed.push((msg.output_index, build_message_item(&msg.item_id, &msg.text)));
    }
    if let Some(msg) = &st.active_msg {
        indexed.push((msg.output_index, build_message_item(&msg.item_id, &msg.text)));
    }
    for tc in st.tool_items.iter().flatten() {
        indexed.push((
            tc.output_index,
            build_function_call_item(&tc.item_id, &tc.call_id, &tc.name, &tc.arguments),
        ));
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    indexed.into_iter().map(|(_, v)| v).collect()
}

fn push_failed(st: &mut StreamFold, code: &str, message: &str) {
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

pub(super) fn stream_response(p: StreamParams) -> Response {
    let route_id = p.meta.route_id.clone();
    let target_model = p.meta.target_model.clone();
    let inner = Box::pin(guard_stream(
        p.rx,
        p.pending,
        OutputGuardCtx {
            db: p.db.clone(),
            metrics: p.metrics,
            request_id: p.meta.request_id,
            app_id: p.meta.app_id.clone(),
            principal_id: p.meta.principal_id,
            api_key_id: p.meta.api_key_id,
            policies: p.output_policies,
            response_format: p.response_format,
        },
    ));

    let in_progress = p
        .meta
        .to_json("in_progress", Value::Array(Vec::new()), None, None, None);
    let mut queue = VecDeque::new();
    let mut next_seq = 0u64;
    push_sse(
        &mut queue,
        &mut next_seq,
        "response.created",
        json!({ "response": in_progress }),
    );
    push_sse(
        &mut queue,
        &mut next_seq,
        "response.in_progress",
        json!({ "response": in_progress }),
    );

    let init = StreamFold {
        inner,
        db: p.db,
        meta: Some(p.meta),
        in_progress_snapshot: in_progress,
        queue,
        next_seq,
        next_output_index: 0,
        active_msg: None,
        completed_msgs: Vec::new(),
        tool_items: Vec::new(),
        input_tokens: 0,
        output_tokens: 0,
        breakdown: TokenBreakdown::default(),
        finished: false,
    };

    let stream = futures::stream::unfold(init, |mut st| async move {
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return Some((Ok::<_, Infallible>(ev), st));
            }
            if st.finished {
                return None;
            }
            let Some(ev) = st.inner.next().await else {
                push_failed(&mut st, "upstream_failed", "Generation ended unexpectedly.");
                continue;
            };
            match ev {
                GuardedEvent::Start(_) => {}
                GuardedEvent::Delta(text) => {
                    if text.is_empty() {
                        continue;
                    }
                    open_message_item(&mut st);
                    if let Some(msg) = st.active_msg.as_mut() {
                        msg.text.push_str(&text);
                        push_sse(
                            &mut st.queue,
                            &mut st.next_seq,
                            "response.output_text.delta",
                            json!({ "item_id": msg.item_id, "output_index": msg.output_index, "content_index": 0, "delta": text }),
                        );
                    }
                }
                GuardedEvent::ToolCallDelta(d) => {
                    if d.index >= MAX_TOOLS {
                        push_failed(&mut st, "upstream_failed", "Tool call index exceeded maximum.");
                        continue;
                    }
                    close_message_item(&mut st);
                    if st.tool_items.len() <= d.index {
                        st.tool_items.resize_with(d.index + 1, || None);
                    }
                    if st.tool_items[d.index].is_none() {
                        let output_index = st.next_output_index;
                        st.next_output_index += 1;
                        let item_id = format!("fc_{}", Uuid::now_v7().simple());
                        let call_id = d.id.unwrap_or_default();
                        let name = d.name.unwrap_or_default();
                        push_sse(
                            &mut st.queue,
                            &mut st.next_seq,
                            "response.output_item.added",
                            json!({
                                "output_index": output_index,
                                "item": { "id": item_id, "type": "function_call", "status": "in_progress", "call_id": call_id, "name": name, "arguments": "" },
                            }),
                        );
                        st.tool_items[d.index] = Some(StreamToolItem {
                            output_index,
                            item_id,
                            call_id,
                            name,
                            arguments: String::new(),
                        });
                    } else if let Some(slot) = st.tool_items[d.index].as_mut() {
                        if let Some(id) = d.id {
                            slot.call_id.push_str(&id);
                        }
                        if let Some(name) = d.name {
                            slot.name.push_str(&name);
                        }
                    }
                    if !d.arguments_delta.is_empty()
                        && let Some(slot) = st.tool_items[d.index].as_mut()
                    {
                        slot.arguments.push_str(&d.arguments_delta);
                        push_sse(
                            &mut st.queue,
                            &mut st.next_seq,
                            "response.function_call_arguments.delta",
                            json!({ "item_id": slot.item_id, "output_index": slot.output_index, "delta": d.arguments_delta }),
                        );
                    }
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
                    if st.active_msg.is_none()
                        && st.completed_msgs.is_empty()
                        && st.tool_items.iter().all(Option::is_none)
                    {
                        open_message_item(&mut st);
                    }
                    close_message_item(&mut st);
                    let mut open_tools: Vec<&StreamToolItem> = st.tool_items.iter().flatten().collect();
                    open_tools.sort_by_key(|t| t.output_index);
                    for tc in open_tools {
                        push_sse(
                            &mut st.queue,
                            &mut st.next_seq,
                            "response.function_call_arguments.done",
                            json!({ "item_id": tc.item_id, "output_index": tc.output_index, "arguments": tc.arguments }),
                        );
                        push_sse(
                            &mut st.queue,
                            &mut st.next_seq,
                            "response.output_item.done",
                            json!({
                                "output_index": tc.output_index,
                                "item": build_function_call_item(&tc.item_id, &tc.call_id, &tc.name, &tc.arguments),
                            }),
                        );
                    }
                    let output_items = Value::Array(collect_ordered_outputs(&st));
                    let (status, incomplete_details) = completion_status(finish_reason);
                    let usage = responses_usage_json(st.input_tokens, st.output_tokens, st.breakdown);
                    let Some(meta) = st.meta.take() else {
                        push_failed(&mut st, "server_error", "Missing response state.");
                        continue;
                    };
                    let resp_json = meta.to_json(
                        status,
                        output_items.clone(),
                        Some(usage.clone()),
                        incomplete_details.clone(),
                        None,
                    );
                    if meta.should_store
                        && let Err(err) = store::commit_response(
                            &st.db,
                            meta,
                            status,
                            finish_reason,
                            output_items,
                            usage,
                            incomplete_details,
                        )
                        .await
                    {
                        let code = err.code.as_str();
                        let msg = err.message.as_deref().unwrap_or("Failed to persist response.");
                        push_failed(&mut st, code, msg);
                        continue;
                    }
                    let ev_name = if status == "incomplete" {
                        "response.incomplete"
                    } else {
                        "response.completed"
                    };
                    push_sse(
                        &mut st.queue,
                        &mut st.next_seq,
                        ev_name,
                        json!({ "response": resp_json }),
                    );
                    st.finished = true;
                }
                GuardedEvent::Blocked(msg) => push_failed(&mut st, "content_filter", &msg),
                GuardedEvent::BufferLimitExceeded => push_failed(
                    &mut st,
                    "content_filter",
                    "Response exceeded guardrail buffer limit.",
                ),
                GuardedEvent::GuardrailError => {
                    push_failed(&mut st, "guardrail_error", "Output guardrail check failed.")
                }
                GuardedEvent::StreamError(code) => push_failed(&mut st, code, "Generation failed."),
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

#[cfg(test)]
mod tests {
    use sqlx::postgres::PgPoolOptions;
    use time::OffsetDateTime;

    use super::*;

    fn test_meta() -> ResponseMeta {
        ResponseMeta {
            response_id: Uuid::nil(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            public_model: "m1".into(),
            target_model: "m1".into(),
            route_id: None,
            request_id: Uuid::nil(),
            app_id: "app1".into(),
            principal_id: Uuid::nil(),
            api_key_id: None,
            previous_response_id: None,
            chain_depth: 1,
            expected_generation: 0,
            should_store: false,
            instructions: None,
            input_items: Value::Array(Vec::new()),
            tools: Value::Array(Vec::new()),
            tool_choice: None,
            parallel_tool_calls: None,
            max_output_tokens: 64,
            text_format: None,
            reasoning: None,
            metadata: json!({}),
        }
    }

    #[tokio::test]
    async fn post_tool_text_is_kept_and_push_failed_preserves_partial_output() {
        let db = PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .expect("lazy pool");
        let meta = test_meta();
        let snap = meta.to_json("in_progress", Value::Array(Vec::new()), None, None, None);
        let mut st = StreamFold {
            inner: Box::pin(futures::stream::empty()),
            db,
            meta: Some(meta),
            in_progress_snapshot: snap,
            queue: VecDeque::new(),
            next_seq: 0,
            next_output_index: 0,
            active_msg: None,
            completed_msgs: Vec::new(),
            tool_items: Vec::new(),
            input_tokens: 0,
            output_tokens: 0,
            breakdown: TokenBreakdown::default(),
            finished: false,
        };

        open_message_item(&mut st);
        if let Some(m) = st.active_msg.as_mut() {
            m.text.push_str("first");
        }
        close_message_item(&mut st);
        // Simulate a tool item at index 1 followed by post-tool text at index 2.
        st.next_output_index += 1;
        st.tool_items.push(Some(StreamToolItem {
            output_index: 1,
            item_id: "fc_1".into(),
            call_id: "call_1".into(),
            name: "fn_1".into(),
            arguments: "{}".into(),
        }));
        open_message_item(&mut st);
        if let Some(m) = st.active_msg.as_mut() {
            m.text.push_str("after tool");
        }
        let ordered = collect_ordered_outputs(&st);
        assert_eq!(ordered.len(), 3);
        assert_eq!(ordered[0]["content"][0]["text"], "first");
        assert_eq!(ordered[1]["type"], "function_call");
        assert_eq!(ordered[2]["content"][0]["text"], "after tool");

        push_failed(&mut st, "overloaded", "Busy");
        let last = st.queue.back().expect("failed event");
        let dbg = format!("{last:?}");
        assert!(dbg.contains("response.failed"));
        assert!(dbg.contains("rate_limit_exceeded"));
        assert!(dbg.contains("after tool"));
    }
}
