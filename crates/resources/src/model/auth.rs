//! A connection's HTTP client, credential header and request sending, shared by the HTTP
//! protocol adapters.
//! Errors are fixed text, never the secret or its reference.

use std::time::Duration;

use kernel::{ApiError, Code, secret::Secret};
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};

use super::http_client;
use crate::connection::{Auth, AuthKind, secrets};

/// The header that carries a connection's credential, marked sensitive.
pub type AuthHeader = (HeaderName, HeaderValue);

/// The egress-pinned client and credential header for a connection. A credential is read under
/// the connection scope from `secrets_dir`; an unreadable one is `unavailable`, like a resource
/// pool's.
pub(crate) async fn connect(
    auth: &Auth,
    reach: crate::egress::Reach,
    timeout: Duration,
    secrets_dir: &std::path::Path,
) -> Result<(reqwest::Client, Option<AuthHeader>), ApiError> {
    let http = http_client(timeout, reach).map_err(ApiError::internal)?;
    let secret = match (&auth.kind, &auth.secret) {
        (AuthKind::None, _) => Ok(None),
        (_, Some(r)) => secrets::resolve(r, secrets_dir).await.map(Some),
        (_, None) => Err("connection auth has no secret reference"),
    };
    let header = secret.and_then(|s| header(auth, s)).map_err(|cause| {
        tracing::error!(cause, "model connection unavailable");
        ApiError::new(Code::Unavailable)
    })?;
    Ok((http, header))
}

/// `Authorization: Bearer <secret>`, `Basic <base64>`, `ApiKey <secret>` or the configured key
/// header; `None` for auth kind `none`. The value is marked sensitive, so it never prints.
fn header(auth: &Auth, secret: Option<Secret>) -> Result<Option<AuthHeader>, &'static str> {
    let (name, raw) = match (auth.kind, secret) {
        (AuthKind::None, _) => return Ok(None),
        (_, None) => return Err("connection credential is unavailable"),
        (AuthKind::Bearer, Some(s)) => (AUTHORIZATION, format!("Bearer {}", s.expose())),
        (AuthKind::Basic, Some(s)) => {
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(s.expose());
            (AUTHORIZATION, format!("Basic {encoded}"))
        }
        (AuthKind::ApiKey, Some(s)) => (AUTHORIZATION, format!("ApiKey {}", s.expose())),
        (_, Some(s)) => (
            HeaderName::from_bytes(auth.header.as_deref().unwrap_or("").as_bytes())
                .map_err(|_| "connection auth header is invalid")?,
            s.expose().to_owned(),
        ),
    };
    let mut value = HeaderValue::from_str(&raw).map_err(|_| "connection credential is not a valid header")?;
    value.set_sensitive(true);
    Ok(Some((name, value)))
}

/// A JSON `POST` to `url` with the credential header. An unparsable URL is `not_sent`.
pub fn post(
    http: &reqwest::Client,
    url: &str,
    auth: Option<&AuthHeader>,
    body: &serde_json::Value,
) -> Result<reqwest::RequestBuilder, super::ProviderError> {
    let url =
        url::Url::parse(url).map_err(|_| super::ProviderError::not_sent("connection base_url is invalid"))?;
    let mut req = http.post(url).json(body);
    if let Some((name, value)) = auth {
        req = req.header(name.clone(), value.clone());
    }
    Ok(req)
}

/// Attach W3C `traceparent` and `tracestate` headers when propagation is active for this request.
pub fn with_trace(
    mut req: reqwest::RequestBuilder,
    trace: Option<&kernel::trace_context::OutboundTrace>,
) -> reqwest::RequestBuilder {
    if let Some(t) = trace {
        req = req.header("traceparent", &t.traceparent);
        if let Some(ts) = &t.tracestate {
            req = req.header("tracestate", ts);
        }
    }
    req
}

/// Send, and answer the response whatever its status. Only for a protocol that must classify
/// an error status by its body (the MCP upstream version probe); the caller bounds the read.
pub(crate) async fn send_any(
    req: reqwest::RequestBuilder,
) -> Result<reqwest::Response, super::ProviderError> {
    req.send().await.map_err(super::send_error)
}

/// Send, then refuse a non-success status (ambiguous: the request arrived).
pub async fn send(req: reqwest::RequestBuilder) -> Result<reqwest::Response, super::ProviderError> {
    let resp = send_any(req).await?;
    if !resp.status().is_success() {
        return Err(super::status_error(resp.status()));
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scheme credentials (search connections) are sent as written and never print.
    #[test]
    fn scheme_headers_are_sensitive() {
        let secret = || Some(Secret::new("reader:pw".to_owned()));
        let auth = |kind| Auth {
            kind,
            secret: None,
            header: None,
        };
        let (name, value) = header(&auth(AuthKind::Basic), secret())
            .expect("ok")
            .expect("header");
        assert_eq!(
            (name.as_str(), value.to_str().expect("ascii")),
            ("authorization", "Basic cmVhZGVyOnB3")
        );
        assert!(value.is_sensitive() && !format!("{value:?}").contains("cmVhZGVyOnB3"));
        let (_, value) = header(&auth(AuthKind::ApiKey), secret())
            .expect("ok")
            .expect("header");
        assert_eq!(value.to_str().expect("ascii"), "ApiKey reader:pw");
        assert!(value.is_sensitive());
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn with_trace_attaches_traceparent_and_tracestate() {
        let client = reqwest::Client::new();
        let t = kernel::trace_context::OutboundTrace {
            traceparent: "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into(),
            tracestate: Some("rojo=00f067aa0ba902b7".into()),
        };
        let req = with_trace(client.post("https://example.test/v1/chat"), Some(&t))
            .build()
            .expect("build request");
        assert_eq!(req.headers()["traceparent"], t.traceparent);
        assert_eq!(req.headers()["tracestate"], "rojo=00f067aa0ba902b7");
    }
}
