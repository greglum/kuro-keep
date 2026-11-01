//! Fixed security headers on every management-origin response: console files, `/api/v1` and
//! `/auth`. App-origin responses, `/_mw/*` and refusals included, get a small baseline that the
//! app's operator-set `header_policy` can replace; the preview origin has its own policy
//! (releases::headers::preview_policy).

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue},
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

/// App-origin baseline. Nothing frames an app origin by design (the console frames only the
/// preview origin), so framing is refused unless the operator's `header_policy` says otherwise.
/// It sets no other CSP directive: an app's content policy belongs to its operator.
const APP_BASELINE: [(&str, &str); 3] = [
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    ("content-security-policy", "frame-ancestors 'none'"),
];

/// Add the app baseline where the response has no value of its own. An operator CSP or
/// `x-frame-options` already decides framing, so the baseline CSP is left out then.
fn app_baseline(h: &mut HeaderMap) {
    let framing_set = h.contains_key("content-security-policy") || h.contains_key("x-frame-options");
    for (name, value) in APP_BASELINE {
        if name == "content-security-policy" && framing_set {
            continue;
        }
        h.entry(name).or_insert(HeaderValue::from_static(value));
    }
}

fn secure(kind: Option<OriginKind>, policy: &Policy, h: &mut HeaderMap) {
    match kind {
        Some(OriginKind::Management) => {
            for (name, value) in policy.iter() {
                h.insert(name.clone(), value.clone());
            }
        }
        Some(OriginKind::App) => app_baseline(h),
        Some(OriginKind::Preview) | None => {}
    }
}

pub async fn apply(State(policy): State<Policy>, req: Request, next: Next) -> Response {
    let kind = req.extensions().get::<RequestCtx>().map(|ctx| ctx.origin.kind);
    let mut response = next.run(req).await;
    secure(kind, &policy, response.headers_mut());
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
        h.get(name).and_then(|v| v.to_str().ok())
    }

    #[test]
    fn app_origin_gets_baseline_that_operator_policy_overrides() {
        let policy: Policy = Arc::new(vec![(
            HeaderName::from_static("x-frame-options"),
            HeaderValue::from_static("DENY"),
        )]);
        // `/_mw/*` and refusals reach the layer with no headers of their own.
        let mut bare = HeaderMap::new();
        secure(Some(OriginKind::App), &policy, &mut bare);
        assert_eq!(get(&bare, "x-content-type-options"), Some("nosniff"));
        assert_eq!(
            get(&bare, "referrer-policy"),
            Some("strict-origin-when-cross-origin")
        );
        assert_eq!(
            get(&bare, "content-security-policy"),
            Some("frame-ancestors 'none'")
        );
        assert_eq!(
            get(&bare, "x-frame-options"),
            None,
            "management policy stays off app origins"
        );

        // An app file carrying the operator's `header_policy` keeps it.
        let mut operator = HeaderMap::new();
        operator.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
        operator.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
        secure(Some(OriginKind::App), &policy, &mut operator);
        assert_eq!(get(&operator, "referrer-policy"), Some("no-referrer"));
        assert_eq!(
            get(&operator, "content-security-policy"),
            None,
            "operator framing choice kept"
        );
        assert_eq!(get(&operator, "x-content-type-options"), Some("nosniff"));

        // The preview origin keeps only its own policy, so the console can still frame it.
        let mut preview = HeaderMap::new();
        secure(Some(OriginKind::Preview), &policy, &mut preview);
        assert!(preview.is_empty());
    }
}
