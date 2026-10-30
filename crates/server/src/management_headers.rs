//! Fixed security headers on every management-origin response: console files, `/api/v1` and
//! `/auth`. App origins use the app's operator-set `header_policy`; the preview origin has its
//! own policy (releases::headers::preview_policy).

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{HeaderName, HeaderValue},
    middleware::Next,
    response::Response,
};
use kernel::{Config, config::OriginKind, context::RequestCtx};

pub type Policy = Arc<Vec<(HeaderName, HeaderValue)>>;

/// The header set for this deployment. The console frames only the preview origin, connects
/// only to its own origin, and is never framed itself. A value that is not a valid header (a
/// preview `public_url` with control characters, say) stops startup instead of silently
/// dropping the CSP.
pub fn policy(config: &Config) -> Result<Policy, String> {
    let frame_src = config
        .origins
        .iter()
        .find(|o| o.kind == OriginKind::Preview)
        .map_or_else(
            || "'none'".to_owned(),
            |o| o.public_url.trim_end_matches('/').to_owned(),
        );
    let csp = format!(
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
         font-src 'self' data:; connect-src 'self'; frame-src {frame_src}; frame-ancestors 'none'; \
         base-uri 'none'; form-action 'self'; object-src 'none'"
    );
    let mut headers = vec![
        ("content-security-policy", csp),
        ("x-frame-options", "DENY".to_owned()),
        ("x-content-type-options", "nosniff".to_owned()),
        ("referrer-policy", "no-referrer".to_owned()),
        ("cross-origin-opener-policy", "same-origin".to_owned()),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()".to_owned(),
        ),
    ];
    if config.secure_cookies() {
        headers.push((
            "strict-transport-security",
            "max-age=63072000; includeSubDomains".to_owned(),
        ));
    }
    let headers = headers
        .into_iter()
        .map(|(k, v)| {
            HeaderValue::from_str(&v)
                .map(|v| (HeaderName::from_static(k), v))
                .map_err(|_| format!("management header {k} is not a valid header value; check the preview origin's public_url"))
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Arc::new(headers))
}

pub async fn apply(State(policy): State<Policy>, req: Request, next: Next) -> Response {
    let management = req
        .extensions()
        .get::<RequestCtx>()
        .is_some_and(|ctx| ctx.origin.kind == OriginKind::Management);
    let mut response = next.run(req).await;
    if management {
        let h = response.headers_mut();
        for (name, value) in policy.iter() {
            h.insert(name.clone(), value.clone());
        }
    }
    response
}
