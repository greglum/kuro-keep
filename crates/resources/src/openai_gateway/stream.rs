//! Streaming SSE response builder and chunk-level output guardrail enforcement for `/v1/chat/completions`.

use std::{collections::VecDeque, convert::Infallible, time::Duration};

use axum::{
    http::HeaderValue,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use kernel::{ApiError, Code};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    generate::StreamMsg,
    guardrails::{
        engine::{EvalStage, PolicySpec, RuleHit, evaluate_text},
        runtime::{HitContext, record_hits_and_enforce_locks},
    },
};

pub(super) fn map_finish_reason(r: Option<&'static str>) -> &'static str {
    match r {
        Some("tool_use") => "tool_calls",
        Some(other) => other,
        None => "stop",
    }
}

pub(super) fn error_from_stream_code(code: &str) -> ApiError {
    match code {
        "overloaded" => ApiError::new(Code::Overloaded),
        "unavailable" => ApiError::new(Code::Unavailable),
        _ => ApiError::new(Code::UpstreamFailed),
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
    pub request_id: Uuid,
    pub app_id: String,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub output_policies: Vec<PolicySpec>,
    pub route_id: Option<String>,
    pub target_model: String,
}

struct StreamFold {
    rx: Option<mpsc::Receiver<StreamMsg>>,
    pending: VecDeque<StreamMsg>,
    queue: VecDeque<Event>,
    id: String,
    model: String,
    created: i64,
    include_usage: bool,
    role_sent: bool,
    finished: bool,
    input_tokens: i64,
    output_tokens: i64,
    db: PgPool,
    request_id: Uuid,
    app_id: String,
    principal_id: Uuid,
    api_key_id: Option<Uuid>,
    output_policies: Vec<PolicySpec>,
    accumulated: String,
}

fn spawn_hit_write(st: &StreamFold, hits: Vec<RuleHit>) {
    if hits.is_empty() {
        return;
    }
    let (db, request_id, app_id, principal_id, api_key_id, policies) = (
        st.db.clone(),
        st.request_id,
        st.app_id.clone(),
        st.principal_id,
        st.api_key_id,
        st.output_policies.clone(),
    );
    tokio::spawn(async move {
        let _ = record_hits_and_enforce_locks(
            &db,
            HitContext {
                request_id,
                app_id: &app_id,
                principal_id,
                api_key_id,
                stage: EvalStage::Output,
            },
            &policies,
            &hits,
        )
        .await;
    });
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

pub(super) fn attach_routing_headers(resp: &mut Response, route_id: Option<&str>, target_model: &str) {
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(target_model) {
        h.insert("x-kurogate-model", v);
    }
    if let Some(r) = route_id
        && let Ok(v) = HeaderValue::from_str(r)
    {
        h.insert("x-kurogate-route", v);
    }
}

pub(super) fn stream_chat_response(p: StreamParams) -> Response {
    let route_id = p.route_id;
    let target_model = p.target_model;
    let init = StreamFold {
        rx: Some(p.rx),
        pending: p.pending,
        queue: VecDeque::new(),
        id: p.id,
        model: p.model,
        created: p.created,
        include_usage: p.include_usage,
        role_sent: false,
        finished: false,
        input_tokens: 0,
        output_tokens: 0,
        db: p.db,
        request_id: p.request_id,
        app_id: p.app_id,
        principal_id: p.principal_id,
        api_key_id: p.api_key_id,
        output_policies: p.output_policies,
        accumulated: String::new(),
    };
    let stream = futures::stream::unfold(init, |mut st| async move {
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return Some((Ok::<_, Infallible>(ev), st));
            }
            if st.finished {
                return None;
            }
            let msg = match st.pending.pop_front() {
                Some(m) => m,
                None => st.rx.as_mut()?.recv().await?,
            };
            match msg {
                StreamMsg::Start(_) => {}
                StreamMsg::Delta(text) => {
                    let emit = if st.output_policies.is_empty() {
                        text
                    } else {
                        st.accumulated.push_str(&text);
                        let full = evaluate_text(&st.output_policies, EvalStage::Output, &st.accumulated);
                        if full.blocked {
                            spawn_hit_write(&st, full.hits);
                            push_role(&mut st);
                            st.queue.push_back(chunk_event(
                                &st.id,
                                &st.model,
                                st.created,
                                json!({}),
                                Some("content_filter"),
                            ));
                            st.queue.push_back(Event::default().data("[DONE]"));
                            st.finished = true;
                            st.rx = None;
                            continue;
                        }
                        evaluate_text(&st.output_policies, EvalStage::Output, &text).text
                    };
                    push_role(&mut st);
                    st.queue.push_back(chunk_event(
                        &st.id,
                        &st.model,
                        st.created,
                        json!({ "content": emit }),
                        None,
                    ));
                }
                StreamMsg::Usage {
                    input_tokens,
                    output_tokens,
                    ..
                } => {
                    st.input_tokens = input_tokens.unwrap_or(0);
                    st.output_tokens = output_tokens.unwrap_or(0);
                }
                StreamMsg::Done { finish_reason, .. } => {
                    if !st.output_policies.is_empty() && !st.accumulated.is_empty() {
                        let out = evaluate_text(&st.output_policies, EvalStage::Output, &st.accumulated);
                        if !out.hits.is_empty() {
                            spawn_hit_write(&st, out.hits);
                        }
                    }
                    push_role(&mut st);
                    st.queue.push_back(chunk_event(
                        &st.id,
                        &st.model,
                        st.created,
                        json!({}),
                        Some(map_finish_reason(finish_reason)),
                    ));
                    if st.include_usage {
                        st.queue.push_back(
                            Event::default().data(
                                json!({
                                    "id": st.id,
                                    "object": "chat.completion.chunk",
                                    "created": st.created,
                                    "model": st.model,
                                    "choices": [],
                                    "usage": {
                                        "prompt_tokens": st.input_tokens,
                                        "completion_tokens": st.output_tokens,
                                        "total_tokens": st.input_tokens + st.output_tokens,
                                    }
                                })
                                .to_string(),
                            ),
                        );
                    }
                    st.queue.push_back(Event::default().data("[DONE]"));
                    st.finished = true;
                }
                StreamMsg::Error { code } => {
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
