//! Shared Server-Sent Events (SSE) formatting for guarded model generation streams.

use std::{convert::Infallible, time::Duration};

use axum::response::{
    IntoResponse, Response,
    sse::{Event, KeepAlive, Sse},
};
use futures::Stream;
use serde_json::{Value, json};

use crate::guardrails::output::GuardedEvent;

pub(crate) fn event(name: &str, data: Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

pub(crate) fn response<S>(stream: S) -> Response
where
    S: Stream<Item = Result<Event, Infallible>> + Send + 'static,
{
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
        .into_response();
    resp.headers_mut()
        .insert("cache-control", axum::http::HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert("x-accel-buffering", axum::http::HeaderValue::from_static("no"));
    resp
}

pub(crate) fn guarded_to_sse(ev: GuardedEvent) -> Option<Event> {
    Some(match ev {
        GuardedEvent::Start(v) => event("start", v),
        GuardedEvent::Delta(text) => event("delta", json!({ "text": text })),
        GuardedEvent::ToolCallDelta(_) | GuardedEvent::InvalidSignature(_) => return None,
        GuardedEvent::Usage { usage_json, .. } => event("usage", usage_json),
        GuardedEvent::Done {
            finish_reason,
            native,
        } => {
            let mut done = json!({});
            if let Some(r) = finish_reason {
                done["finish_reason"] = json!(r);
            }
            if let Some(n) = native {
                done["native"] = n;
            }
            event("done", done)
        }
        GuardedEvent::Blocked(message) => {
            event("error", json!({ "code": "content_filter", "message": message }))
        }
        GuardedEvent::BufferLimitExceeded => event(
            "error",
            json!({
                "code": "content_filter",
                "message": "Response exceeded guardrail buffer limit.",
            }),
        ),
        GuardedEvent::GuardrailError => event(
            "error",
            json!({
                "code": "upstream_failed",
                "message": "Output guardrail check failed.",
            }),
        ),
        GuardedEvent::StreamError(code) => event("error", json!({ "code": code })),
    })
}
