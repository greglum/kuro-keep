//! Bounded output-guardrail SSE wrapper for `/_mw/api/v1/models/{resource}/generate`.

use std::{collections::VecDeque, convert::Infallible, time::Duration};

use axum::response::{
    IntoResponse, Response,
    sse::{Event, KeepAlive, Sse},
};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    engine::PolicySpec,
    runtime::{MAX_BUFFERED_OUTPUT_BYTES, OutputVerdict, evaluate_output_with_policies},
};
use crate::generate::{StreamMsg, to_sse};

fn sse_event(name: &str, data: serde_json::Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

/// Buffer bounded output deltas whenever output guardrail policies apply, evaluate once before
/// emitting any content, and terminate with `error(code: "content_filter")` on block.
pub(crate) fn guarded_app_sse(
    rx: mpsc::Receiver<StreamMsg>,
    db: PgPool,
    request_id: Uuid,
    app_id: String,
    principal_id: Uuid,
    output_policies: Vec<PolicySpec>,
) -> Response {
    struct Fold {
        rx: Option<mpsc::Receiver<StreamMsg>>,
        queue: VecDeque<Event>,
        held_usage: Option<Event>,
        accumulated: String,
        db: PgPool,
        request_id: Uuid,
        app_id: String,
        principal_id: Uuid,
        output_policies: Vec<PolicySpec>,
        finished: bool,
    }
    let init = Fold {
        rx: Some(rx),
        queue: VecDeque::new(),
        held_usage: None,
        accumulated: String::new(),
        db,
        request_id,
        app_id,
        principal_id,
        output_policies,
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
            let msg = st.rx.as_mut()?.recv().await?;
            match msg {
                StreamMsg::Start(v) => st.queue.push_back(sse_event("start", v)),
                StreamMsg::Delta(text) => {
                    if st.accumulated.len().saturating_add(text.len()) > MAX_BUFFERED_OUTPUT_BYTES {
                        st.queue.push_back(sse_event(
                            "error",
                            json!({
                                "code": "content_filter",
                                "message": "Response exceeded guardrail buffer limit.",
                            }),
                        ));
                        st.finished = true;
                        st.rx = None;
                        continue;
                    }
                    st.accumulated.push_str(&text);
                }
                StreamMsg::Usage { usage_json, .. } => {
                    st.held_usage = Some(sse_event("usage", usage_json));
                }
                StreamMsg::Done {
                    finish_reason,
                    native,
                } => {
                    match evaluate_output_with_policies(
                        &st.db,
                        st.request_id,
                        &st.app_id,
                        st.principal_id,
                        None,
                        &st.output_policies,
                        &st.accumulated,
                    )
                    .await
                    {
                        Ok(OutputVerdict::Allow(safe)) => {
                            if !safe.is_empty() {
                                st.queue.push_back(sse_event("delta", json!({ "text": safe })));
                            }
                            if let Some(u) = st.held_usage.take() {
                                st.queue.push_back(u);
                            }
                            st.queue.push_back(to_sse(StreamMsg::Done {
                                finish_reason,
                                native,
                            }));
                        }
                        Ok(OutputVerdict::Block(msg)) => {
                            if let Some(u) = st.held_usage.take() {
                                st.queue.push_back(u);
                            }
                            st.queue.push_back(sse_event(
                                "error",
                                json!({ "code": "content_filter", "message": msg }),
                            ));
                        }
                        Err(_) => {
                            if let Some(u) = st.held_usage.take() {
                                st.queue.push_back(u);
                            }
                            st.queue.push_back(sse_event(
                                "error",
                                json!({
                                    "code": "upstream_failed",
                                    "message": "Output guardrail check failed.",
                                }),
                            ));
                        }
                    }
                    st.finished = true;
                }
                StreamMsg::Error { code, .. } => {
                    if let Some(u) = st.held_usage.take() {
                        st.queue.push_back(u);
                    }
                    st.queue.push_back(sse_event("error", json!({ "code": code })));
                    st.finished = true;
                }
            }
        }
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
        .into_response()
}
