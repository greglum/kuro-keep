//! Per-request OTel `SPAN_KIND_SERVER` layer for `resources::router`.
//! Uses Axum's matched route template (`MatchedPath`) so dynamic parameters and query strings
//! never leak into trace names or attributes.

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use axum::{
    body::{Body, BodyDataStream},
    extract::{MatchedPath, Request, State as AxState},
    middleware::Next,
    response::Response,
};
use futures::Stream;
use kernel::context::RequestCtx;

use super::{
    Telemetry,
    otlp::{AttrValue, SpanRecord},
};

struct ServerSpanGuard {
    telemetry: Arc<Telemetry>,
    trace: kernel::trace_context::TraceContext,
    name: String,
    method: &'static str,
    route: Option<String>,
    status: u16,
    request_id: uuid::Uuid,
    app_id: Option<String>,
    start_ns: u128,
}

impl Drop for ServerSpanGuard {
    fn drop(&mut self) {
        let error_code = (self.status >= 500).then_some("http_5xx");
        let mut attrs = vec![
            (
                "http.request.method".to_owned(),
                AttrValue::Str(self.method.to_owned()),
            ),
            (
                "http.response.status_code".to_owned(),
                AttrValue::Int(i64::from(self.status)),
            ),
            (
                "kurokeep.request_id".to_owned(),
                AttrValue::Str(self.request_id.to_string()),
            ),
        ];
        if let Some(route) = self.route.take() {
            attrs.push(("http.route".to_owned(), AttrValue::Str(route)));
        }
        if let Some(app_id) = self.app_id.take() {
            attrs.push(("kurokeep.app_id".to_owned(), AttrValue::Str(app_id)));
        }
        if let Some(err) = error_code {
            attrs.push(("error.type".to_owned(), AttrValue::Str(err.into())));
        }
        self.telemetry.enqueue(SpanRecord {
            trace: self.trace.clone(),
            name: std::mem::take(&mut self.name),
            kind: 2,
            start_unix_nano: self.start_ns,
            end_unix_nano: Telemetry::now_unix_nano(),
            attributes: attrs,
            error_code,
        });
    }
}

struct GuardedStream {
    inner: Pin<Box<BodyDataStream>>,
    guard: Option<ServerSpanGuard>,
}

impl Stream for GuardedStream {
    type Item = Result<axum::body::Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let poll = self.inner.as_mut().poll_next(cx);
        if matches!(poll, Poll::Ready(None)) {
            drop(self.guard.take());
        }
        poll
    }
}

/// Emit a `SPAN_KIND_SERVER` span carrying the `RequestCtx::trace` ID echoed in `traceparent`,
/// closing when the response body finishes streaming or is dropped.
pub async fn server_span_layer(
    AxState(telemetry): AxState<Arc<Telemetry>>,
    req: Request,
    next: Next,
) -> Response {
    if !telemetry.is_enabled() {
        return next.run(req).await;
    }
    let Some(ctx) = req.extensions().get::<RequestCtx>().cloned() else {
        return next.run(req).await;
    };
    if !ctx.trace.sampled {
        return next.run(req).await;
    }
    let start_ns = Telemetry::now_unix_nano();
    let method = kernel::context::bounded_method(req.method());
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| super::record::cap_span_str(p.as_str()));
    let resp = next.run(req).await;
    let status = resp.status().as_u16();
    let name = match &route {
        Some(r) => super::record::cap_span_str(&format!("{method} {r}")),
        None => method.to_owned(),
    };
    let guard = ServerSpanGuard {
        telemetry,
        trace: ctx.trace,
        name,
        method,
        route,
        status,
        request_id: ctx.id,
        app_id: ctx.origin.app.clone(),
        start_ns,
    };
    let (parts, body) = resp.into_parts();
    let stream = GuardedStream {
        inner: Box::pin(body.into_data_stream()),
        guard: Some(guard),
    };
    Response::from_parts(parts, Body::from_stream(stream))
}
