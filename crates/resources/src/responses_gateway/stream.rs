//! Streaming SSE builder for `POST /v1/responses`, emitting named OpenAI Responses events
//! with strictly monotonic `sequence_number` and committing persisted rows before `response.completed`.

use std::{
    collections::{HashSet, VecDeque},
    convert::Infallible,
};

use axum::response::Response;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    store,
    wire::{ResponseMeta, completion_status, responses_usage_json},
};
use crate::{
    guardrails::{
        engine::PolicySpec,
        output::{GuardedEvent, OutputGuardCtx, guard_stream},
    },
    model::{
        ResponseFormat, StreamAbort, StreamMsg, TokenBreakdown,
        tools::{MAX_TOOLS, generated_id, merge_signature_fragment},
    },
    state::State,
};
use fold::{
    StreamFold, StreamToolItem, close_message_item, collect_ordered_outputs, open_message_item, push_failed,
    push_sse,
};

mod fold;
mod owner;

pub(super) struct StreamParams {
    pub state: State,
    pub rx: mpsc::Receiver<StreamMsg>,
    pub pending: VecDeque<StreamMsg>,
    pub output_policies: std::sync::Arc<[PolicySpec]>,
    pub response_format: Option<ResponseFormat>,
    pub meta: ResponseMeta,
    pub abort: StreamAbort,
}

pub(super) fn stream_response(p: StreamParams) -> Response {
    let db = p.state.kernel.db.clone();
    let inner = Box::pin(guard_stream(
        p.rx,
        p.pending,
        OutputGuardCtx {
            db: db.clone(),
            metrics: p.state.metrics.clone(),
            request_id: p.meta.request_id,
            app_id: p.meta.app_id.clone(),
            principal_id: p.meta.principal_id,
            api_key_id: p.meta.api_key_id,
            policies: p.output_policies,
            response_format: p.response_format,
            abort: Some(p.abort.clone()),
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
        db,
        meta: Some(p.meta),
        in_progress_snapshot: in_progress,
        queue,
        next_seq,
        next_output_index: 0,
        active_msg: None,
        completed_msgs: Vec::new(),
        tool_items: Vec::new(),
        early_invalid_signatures: HashSet::new(),
        input_tokens: None,
        output_tokens: None,
        breakdown: TokenBreakdown::default(),
        finished: false,
    };

    let (sse_tx, sse_rx) = mpsc::channel(crate::generate::BUFFER);
    p.state.tracker.spawn(owner::run_response_owner(
        init,
        sse_tx,
        p.state.shutdown.clone(),
        p.state.stall,
        p.abort,
    ));
    let stream = futures::stream::unfold(sse_rx, |mut rx| async move {
        rx.recv().await.map(|ev| (Ok::<_, Infallible>(ev), rx))
    });
    crate::sse::response(stream)
}

fn apply_tool_call_delta(st: &mut StreamFold, d: crate::model::ToolCallDelta) {
    if d.index >= MAX_TOOLS {
        push_failed(st, "upstream_failed", "Tool call index exceeded maximum.");
        return;
    }
    close_message_item(st);
    if st.tool_items.len() <= d.index {
        st.tool_items.resize_with(d.index + 1, || None);
    }
    if st.tool_items[d.index].is_none() {
        let output_index = st.next_output_index;
        st.next_output_index += 1;
        let item_id = generated_id("fc", Uuid::now_v7());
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
            thought_signature: st.early_invalid_signatures.remove(&d.index).then(String::new),
        });
    } else if let Some(slot) = st.tool_items[d.index].as_mut() {
        if slot.call_id.is_empty()
            && let Some(id) = d.id
        {
            slot.call_id = id;
        }
        if slot.name.is_empty()
            && let Some(name) = d.name
        {
            slot.name = name;
        }
    }
    if let Some(sig) = d.thought_signature
        && let Some(slot) = st.tool_items[d.index].as_mut()
    {
        merge_signature_fragment(&mut slot.thought_signature, &sig);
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

fn build_stream(
    init: StreamFold,
) -> impl futures::Stream<Item = Result<axum::response::sse::Event, Infallible>> + Send {
    futures::stream::unfold(init, |mut st| async move {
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
                // Not output: invalidate the call, or remember it until the call opens.
                GuardedEvent::InvalidSignature(index) => match st.tool_items.get_mut(index) {
                    Some(Some(slot)) => slot.thought_signature = Some(String::new()),
                    _ => {
                        st.early_invalid_signatures.insert(index);
                    }
                },
                GuardedEvent::ToolCallDelta(d) => apply_tool_call_delta(&mut st, d),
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
                                "item": tc.to_item(),
                            }),
                        );
                    }
                    let output_items = Value::Array(collect_ordered_outputs(&st));
                    let (status, incomplete_details) = completion_status(finish_reason);
                    let usage = match (st.input_tokens, st.output_tokens) {
                        (Some(i), Some(o)) => Some(responses_usage_json(i, o, st.breakdown)),
                        _ => None,
                    };
                    let Some(meta) = st.meta.take() else {
                        push_failed(&mut st, "server_error", "Missing response state.");
                        continue;
                    };
                    let resp_json = meta.to_json(
                        status,
                        output_items.clone(),
                        usage.clone(),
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
                            usage.unwrap_or(Value::Null),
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
    })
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
            early_invalid_signatures: HashSet::new(),
            input_tokens: None,
            output_tokens: None,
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
            thought_signature: None,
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

    #[tokio::test]
    async fn repeated_tool_delta_id_and_name_chunks_are_not_concatenated() {
        let db = PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .expect("lazy pool");
        let meta = test_meta();
        let snap = meta.to_json("in_progress", Value::Array(Vec::new()), None, None, None);
        let deltas = vec![
            crate::model::ToolCallDelta {
                index: 0,
                id: Some("call_1".into()),
                name: Some("get_weather".into()),
                arguments_delta: "{\"city\":".into(),
                thought_signature: None,
            },
            crate::model::ToolCallDelta {
                index: 0,
                id: Some("call_1".into()),
                name: Some("get_weather".into()),
                arguments_delta: "\"NYC\"}".into(),
                thought_signature: None,
            },
        ];

        let mut st = StreamFold {
            inner: Box::pin(futures::stream::empty()),
            db: db.clone(),
            meta: Some(meta.clone()),
            in_progress_snapshot: snap.clone(),
            queue: VecDeque::new(),
            next_seq: 0,
            next_output_index: 0,
            active_msg: None,
            completed_msgs: Vec::new(),
            tool_items: Vec::new(),
            early_invalid_signatures: HashSet::new(),
            input_tokens: None,
            output_tokens: None,
            breakdown: TokenBreakdown::default(),
            finished: false,
        };
        for d in deltas {
            apply_tool_call_delta(&mut st, d);
        }
        let slot = st.tool_items[0].as_ref().expect("tool slot");
        assert_eq!(slot.call_id, "call_1");
        assert_eq!(slot.name, "get_weather");
        assert_eq!(slot.arguments, "{\"city\":\"NYC\"}");

        // Drive build_stream end-to-end with should_store=false and inspect emitted SSE events.
        let stream_fold = StreamFold {
            inner: Box::pin(futures::stream::iter(vec![
                GuardedEvent::ToolCallDelta(crate::model::ToolCallDelta {
                    index: 0,
                    id: Some("call_1".into()),
                    name: Some("get_weather".into()),
                    arguments_delta: "{\"city\":".into(),
                    thought_signature: None,
                }),
                GuardedEvent::ToolCallDelta(crate::model::ToolCallDelta {
                    index: 0,
                    id: Some("call_1".into()),
                    name: Some("get_weather".into()),
                    arguments_delta: "\"NYC\"}".into(),
                    thought_signature: None,
                }),
                GuardedEvent::Done {
                    finish_reason: Some("tool_calls"),
                    native: None,
                },
            ])),
            db,
            meta: Some(meta),
            in_progress_snapshot: snap,
            queue: VecDeque::new(),
            next_seq: 0,
            next_output_index: 0,
            active_msg: None,
            completed_msgs: Vec::new(),
            tool_items: Vec::new(),
            early_invalid_signatures: HashSet::new(),
            input_tokens: None,
            output_tokens: None,
            breakdown: TokenBreakdown::default(),
            finished: false,
        };
        let sse_events: Vec<_> = build_stream(stream_fold).collect().await;
        let dbg = format!("{sse_events:?}");
        assert!(dbg.contains("call_1"));
        assert!(dbg.contains("get_weather"));
        assert!(!dbg.contains("call_1call_1"));
        assert!(!dbg.contains("get_weatherget_weather"));
    }
}
