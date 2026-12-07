//! Per-request context: request id, resolved origin and client address, plus the session types
//! other crates read. The access crate inserts `Option<Session>`; extractors here enforce kind.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use axum::{
    extract::{ConnectInfo, FromRequestParts, Request, State},
    http::{HeaderMap, Method, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use tracing::Instrument as _;
use uuid::Uuid;

pub use crate::operator_token::{OperatorScope, SessionAuth};

use crate::{
    Kernel,
    config::{Config, OriginConfig, OriginKind},
    error::{ApiError, Code},
    trace_context::TraceContext,
};

#[derive(Debug, Clone)]
pub struct RequestCtx {
    pub id: Uuid,
    pub origin: Arc<OriginConfig>,
    pub preview_label: Option<String>,
    pub client_ip: Option<IpAddr>,
    pub trace: TraceContext,
}

impl RequestCtx {
    pub fn app_id(&self) -> Option<&str> {
        self.origin.app.as_deref()
    }

    pub fn err(&self, code: Code) -> ApiError {
        ApiError::new(code).request(self.id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Principal {
    pub id: Uuid,
    pub issuer: String,
    pub subject: String,
    pub display_name: Option<String>,
    pub is_operator: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    Management,
    App,
    Preview,
}

impl From<OriginKind> for SessionKind {
    fn from(k: OriginKind) -> Self {
        match k {
            OriginKind::Management => Self::Management,
            OriginKind::App => Self::App,
            OriginKind::Preview => Self::Preview,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Session {
    pub id: Uuid,
    pub principal: Principal,
    pub kind: SessionKind,
    pub app_id: Option<String>,
    pub host: String,
    pub csrf_token: String,
    pub auth: SessionAuth,
}

/// Bounded, low-cardinality HTTP method label for spans and access logs.
pub fn bounded_method(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        _ => "OTHER",
    }
}

/// Bounded, low-cardinality route surface label for spans and access logs.
pub fn classify_surface(path: &str, kind: OriginKind) -> &'static str {
    if path == "/healthz" {
        "healthz"
    } else if path == "/readyz" {
        "readyz"
    } else if let Some(surface) = crate::api_key::classify_path(path) {
        match surface {
            crate::api_key::GatewaySurface::Anthropic => "anthropic_gateway",
            crate::api_key::GatewaySurface::OpenAi => "openai_gateway",
            crate::api_key::GatewaySurface::Mcp => "mcp",
        }
    } else if path == "/v1" {
        "openai_gateway"
    } else if path.starts_with("/api/") {
        "admin_api"
    } else if path.starts_with("/auth/") || path.starts_with("/_mw/auth/") {
        "auth"
    } else if path.starts_with("/_mw/") {
        "app_api"
    } else if path.starts_with("/_r/") {
        "release_asset"
    } else if path.starts_with("/_preview/") {
        "preview"
    } else {
        match kind {
            OriginKind::Management => "console",
            OriginKind::App => "app_release",
            OriginKind::Preview => "preview",
        }
    }
}

fn insert_request_id(response: &mut Response, id: Uuid) {
    if let Ok(v) = id.to_string().parse() {
        response.headers_mut().insert("x-mw-request-id", v);
    }
}

/// Resolve the origin from `Host`, attach a request id and W3C `TraceContext`, and wrap the
/// request inside an `http_request` tracing span. Unknown hosts exit before span creation.
pub async fn resolve_origin(State(kernel): State<Kernel>, mut req: Request, next: Next) -> Response {
    let id = Uuid::now_v7();
    let host = host_of(req.headers());
    let Some((origin, preview_label)) = host.as_deref().and_then(|h| kernel.config.resolve_origin_host(h))
    else {
        let mut response = ApiError::new(Code::UnknownOrigin)
            .request(id)
            .fix("Use a host name this deployment serves; an operator configures origins.")
            .into_response();
        insert_request_id(&mut response, id);
        return response;
    };
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    let client_ip = peer.map(|p| client_ip(&kernel.config, p, req.headers()));
    let trace = if kernel.config.telemetry.is_enabled() {
        TraceContext::from_headers(
            req.headers(),
            kernel.config.telemetry.sample_ratio,
            kernel.config.telemetry.respect_parent_sampling,
        )
    } else {
        TraceContext::from_headers(req.headers(), 0.0, true)
    };
    let origin_kind = origin.kind;
    let app_id = origin.app.as_deref();
    let bounded_method = bounded_method(req.method());
    let surface = classify_surface(req.uri().path(), origin_kind);
    let trace_id = trace.trace_id_hex();
    let span_id = trace.span_id_hex();
    let parent_span_id = trace.parent_span_id_hex();
    let sampled = trace.sampled;
    let outbound_traceparent = trace.traceparent();

    let span = tracing::info_span!(
        "http_request",
        request_id = %id,
        trace_id = %trace_id,
        span_id = %span_id,
        parent_span_id = parent_span_id.as_deref(),
        sampled = sampled,
        origin_kind = ?origin_kind,
        app_id = app_id,
        method = %bounded_method,
        surface,
        status = tracing::field::Empty,
        latency_ms = tracing::field::Empty
    );

    let ctx = RequestCtx {
        id,
        origin: Arc::new(origin.clone()),
        preview_label: preview_label.map(str::to_owned),
        client_ip,
        trace: trace.clone(),
    };
    req.extensions_mut().insert(ctx);

    let started = std::time::Instant::now();
    let mut response = crate::error::REQUEST_ID
        .scope(
            id,
            crate::trace_context::TRACE_CONTEXT.scope(trace, next.run(req)),
        )
        .instrument(span.clone())
        .await;
    let latency_ms = started.elapsed().as_millis() as u64;
    span.record("status", response.status().as_u16());
    span.record("latency_ms", latency_ms);

    insert_request_id(&mut response, id);
    if let Ok(v) = outbound_traceparent.parse() {
        response.headers_mut().insert("traceparent", v);
    }
    response
}

/// The value of the first `Cookie` pair named `name`, across every `Cookie` header.
pub fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

fn host_of(headers: &HeaderMap) -> Option<String> {
    let mut vals = headers.get_all(axum::http::header::HOST).iter();
    let raw = vals.next()?.to_str().ok()?;
    if vals.next().is_some()
        || raw.is_empty()
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'@' | b'\\'))
    {
        return None;
    }
    let host = match raw.rsplit_once(':') {
        Some((h, port)) => {
            if h.is_empty()
                || h.contains(':')
                || port.is_empty()
                || !port.bytes().all(|b| b.is_ascii_digit())
                || !port.parse::<u16>().is_ok_and(|p| p > 0)
            {
                return None;
            }
            h
        }
        None => raw,
    };
    Some(host.to_ascii_lowercase())
}

/// Honor `X-Forwarded-For` only from configured proxies; take the rightmost untrusted hop.
fn client_ip(config: &Config, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    resolve_client_ip(&config.trusted_proxies, peer, headers)
}

fn resolve_client_ip(trusted_proxies: &[ipnet::IpNet], peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    let trusted = |ip: &IpAddr| {
        let canonical = ip.to_canonical();
        trusted_proxies
            .iter()
            .any(|n| n.contains(ip) || n.contains(&canonical))
    };
    if !trusted(&peer) {
        return peer.to_canonical();
    }
    let forwarded = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|s| s.trim().parse::<IpAddr>().ok())
        .collect::<Vec<_>>();
    forwarded
        .into_iter()
        .rev()
        .find(|ip| !trusted(ip))
        .unwrap_or(peer)
        .to_canonical()
}

impl<S: Send + Sync> FromRequestParts<S> for RequestCtx {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<RequestCtx>()
            .cloned()
            .ok_or_else(|| ApiError::internal("missing request context"))
    }
}

fn session_of(parts: &Parts) -> Option<Session> {
    parts.extensions.get::<Option<Session>>().cloned().flatten()
}

/// A management session (any principal; publishers use this, then check per app). The session
/// layer only attaches a session whose kind matches the origin it was presented on.
pub struct ManagementSession(pub Session);

impl<S: Send + Sync> FromRequestParts<S> for ManagementSession {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let session = session_of(parts).ok_or_else(|| ApiError::new(Code::Unauthenticated))?;
        if session.kind != SessionKind::Management {
            return Err(ApiError::new(Code::Forbidden)
                .fix("Call this route on the management origin with a management session."));
        }
        Ok(Self(session))
    }
}

/// A management session whose principal is currently an operator.
pub struct Operator(pub Session);

impl<S: Send + Sync> FromRequestParts<S> for Operator {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, s: &S) -> Result<Self, Self::Rejection> {
        let ManagementSession(session) = ManagementSession::from_request_parts(parts, s).await?;
        if !session.principal.is_operator {
            return Err(ApiError::new(Code::Forbidden)
                .fix("This route needs an operator; ask an operator to make you one."));
        }
        Ok(Self(session))
    }
}

/// An app-origin session bound to the app resolved from this origin.
pub struct AppSession {
    pub session: Session,
    pub app_id: String,
}

impl<S: Send + Sync> FromRequestParts<S> for AppSession {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, s: &S) -> Result<Self, Self::Rejection> {
        let ctx = RequestCtx::from_request_parts(parts, s).await?;
        let app = ctx
            .app_id()
            .ok_or_else(|| ctx.err(Code::AppContextMismatch))?
            .to_owned();
        let session = session_of(parts).ok_or_else(|| ctx.err(Code::Unauthenticated))?;
        if session.kind != SessionKind::App || session.app_id.as_deref() != Some(app.as_str()) {
            return Err(ctx.err(Code::AppContextMismatch));
        }
        Ok(Self { session, app_id: app })
    }
}

#[cfg(test)]
mod host_tests {
    use super::host_of;
    use axum::http::{HeaderMap, HeaderValue};

    #[test]
    fn host_of_enforces_single_well_formed_authority() {
        for (raw, want) in [
            ("Preview.Example.Test", Some("preview.example.test")),
            ("preview.example.test:8443", Some("preview.example.test")),
            ("preview.test:", None),
            ("preview.test:0", None),
            ("preview.test:70000", None),
            ("preview.test:abc", None),
            ("a:b:80", None),
            ("user@preview.test", None),
            ("preview.test/path", None),
            ("preview.test\\x", None),
            ("preview.test extra", None),
            ("", None),
        ] {
            let mut h = HeaderMap::new();
            h.insert("host", HeaderValue::from_static(raw));
            assert_eq!(host_of(&h).as_deref(), want, "raw={raw:?}");
        }

        let mut dup = HeaderMap::new();
        dup.append("host", HeaderValue::from_static("a.example.test"));
        dup.append("host", HeaderValue::from_static("b.example.test"));
        assert_eq!(host_of(&dup), None);
    }
}

#[cfg(test)]
mod client_ip_tests {
    use std::net::IpAddr;

    use axum::http::{HeaderMap, HeaderValue};

    use super::resolve_client_ip;

    #[test]
    fn client_ip_respects_proxy_cidrs_and_normalizes_mapped_addresses() {
        for (cidr, peer, forwarded, expected) in [
            (
                "192.168.240.2/32",
                "::ffff:192.168.240.2",
                "198.51.100.1, ::ffff:203.0.113.5, ::ffff:192.168.240.2",
                "203.0.113.5",
            ),
            (
                "192.168.240.2/32",
                "::ffff:203.0.113.9",
                "198.51.100.1",
                "203.0.113.9",
            ),
            (
                "::ffff:192.168.240.2/128",
                "::ffff:192.168.240.2",
                "198.51.100.1",
                "198.51.100.1",
            ),
            ("2001:db8::/32", "2001:db8:1::42", "2001:db9::5", "2001:db9::5"),
            ("::/0", "198.51.100.1", "203.0.113.5", "198.51.100.1"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-for", HeaderValue::from_static(forwarded));
            let trusted_proxies = [cidr.parse().expect("valid proxy CIDR")];
            let peer_ip = peer.parse().expect("valid peer IP address");
            let expected_ip = expected.parse::<IpAddr>().expect("valid client IP address");
            assert_eq!(
                resolve_client_ip(&trusted_proxies, peer_ip, &headers),
                expected_ip,
                "cidr={cidr}, peer={peer}, forwarded={forwarded}"
            );
        }
    }
}
