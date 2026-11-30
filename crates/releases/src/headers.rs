//! Response headers on app and preview origins, and the one owner of the app header policy.
//!
//! An app's `header_policy` is operator configuration: a flat JSON object of header name to
//! string value, e.g. `{"content-security-policy": "default-src 'self'", "x-frame-options":
//! "DENY"}`. The admin API stores only names in [`ALLOWED`] ([`check_policy`]), and serving
//! applies only those names, so headers this crate owns for correctness or session safety
//! (`set-cookie`, `cache-control`, `x-mw-*`, CORS) can never be set by it. Every app-origin
//! response also gets [`app_baseline`] where the policy sets none (server/src/management_headers.rs).

use axum::{
    http::{HeaderMap, HeaderName, HeaderValue},
    response::Response,
};
use serde_json::{Map, Value};

/// Response headers an operator may set on an app. Anything else is refused on save and
/// skipped on serving.
pub const ALLOWED: [&str; 8] = [
    "x-content-type-options",
    "content-security-policy",
    "strict-transport-security",
    "x-frame-options",
    "referrer-policy",
    "permissions-policy",
    "cross-origin-opener-policy",
    "cross-origin-resource-policy",
];

/// Longest value an app's `header_policy` may set (release manifests bound theirs separately).
pub const MAX_VALUE: usize = 4096;

/// Header names must be allowed and lowercase; values printable ASCII and bounded. The error
/// is a short operator-facing message.
pub fn check_policy(policy: &Map<String, Value>) -> Result<(), String> {
    for (name, value) in policy {
        if !ALLOWED.contains(&name.as_str()) {
            return Err(format!("header {name:?} is not allowed in header_policy"));
        }
        let Some(v) = value.as_str() else {
            return Err(format!("header {name} must be a string"));
        };
        if v.is_empty() || v.len() > MAX_VALUE || !v.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            return Err(format!(
                "header {name} must be 1 to {MAX_VALUE} printable ASCII characters"
            ));
        }
    }
    Ok(())
}

/// Apply the policy to a response, skipping entries outside [`ALLOWED`] or with invalid
/// values. A header the serving code already set (the manifest's
/// `cross-origin-resource-policy` exception, or `same-origin` on a protected app's file) is kept.
pub fn apply_policy(headers: &mut HeaderMap, policy: &Value) {
    let Some(map) = policy.as_object() else { return };
    for (k, v) in map {
        let name = k.to_ascii_lowercase();
        if !ALLOWED.contains(&name.as_str()) {
            continue;
        }
        let (Ok(n), Some(Ok(val))) = (
            HeaderName::from_bytes(name.as_bytes()),
            v.as_str().map(HeaderValue::from_str),
        ) else {
            continue;
        };
        if !headers.contains_key(&n) {
            headers.insert(n, val);
        }
    }
}

/// App-origin baseline. Nothing frames an app origin by design (the console frames only the
/// preview origin), so framing is refused unless the operator's `header_policy` says otherwise.
/// It sets no other CSP directive: an app's content policy belongs to its operator. Every name
/// is in [`ALLOWED`], so the operator can replace each one.
const APP_BASELINE: [(&str, &str); 3] = [
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    ("content-security-policy", "frame-ancestors 'none'"),
];

/// Add the app baseline where the response has no value of its own. An operator CSP or
/// `x-frame-options` already decides framing, so the baseline CSP is left out then.
pub fn app_baseline(h: &mut HeaderMap) {
    let framing_set = h.contains_key("content-security-policy") || h.contains_key("x-frame-options");
    for (name, value) in APP_BASELINE {
        if name == "content-security-policy" && framing_set {
            continue;
        }
        h.entry(name).or_insert(HeaderValue::from_static(value));
    }
}

/// Fail-closed preview fallback for responses that never reach `preview::serve` (such as health
/// probes, wrong-origin 404s, admission 503s, and request timeouts). Non-overwriting so
/// `preview_policy` keeps its frame-ancestors and cross-origin rules intact.
const PREVIEW_BASELINE: [(&str, &str); 6] = [
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "no-referrer"),
    ("x-robots-tag", "noindex"),
    ("cache-control", "no-store"),
    (
        "content-security-policy",
        "default-src 'none'; frame-ancestors 'none'",
    ),
    ("cross-origin-resource-policy", "same-origin"),
];

pub fn preview_baseline(h: &mut HeaderMap) {
    for (name, value) in PREVIEW_BASELINE {
        h.entry(name).or_insert(HeaderValue::from_static(value));
    }
}

pub fn set(response: &mut Response, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        response.headers_mut().insert(name, v);
    }
}

pub fn release_tag(response: &mut Response, app: &str, release: &str) {
    set(response, "x-mw-release", &format!("{app}@{release}"));
}

/// The preview origin's fixed policy: nothing can connect out, submit forms, open popups or
/// navigate the top window, and only the management origin may frame it.
///
/// Both framed and top-level previews carry `sandbox allow-scripts allow-same-origin` on the
/// separate preview origin so subresources arrive as `Sec-Fetch-Site: same-origin` alongside the
/// partitioned `HttpOnly` preview cookie. Cross-origin framing is restricted by `frame-ancestors`,
/// `connect-src 'none'` blocks script requests, and service-worker scripts are refused
/// ([`crate::preview`]), so the origin gains no API and no persistent control.
///
/// `cross-origin-resource-policy` is `"cross-origin"` only when `!top_level &&
/// cross_origin_resource`; all other preview responses get `"same-origin"`.
pub fn preview_policy_with_corp(
    response: &mut Response,
    management_url: &str,
    top_level: bool,
    cross_origin_resource: bool,
) {
    let sandbox = "sandbox allow-scripts allow-same-origin";
    let csp = format!(
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; \
         img-src 'self' data:; font-src 'self' data:; media-src 'self'; connect-src 'none'; \
         form-action 'none'; base-uri 'none'; object-src 'none'; \
         frame-ancestors {management_url}; {sandbox}"
    );
    set(response, "content-security-policy", &csp);
    set(response, "referrer-policy", "no-referrer");
    set(response, "cache-control", "no-store");
    set(response, "x-robots-tag", "noindex");
    set(response, "x-content-type-options", "nosniff");
    let corp = if !top_level && cross_origin_resource {
        "cross-origin"
    } else {
        "same-origin"
    };
    set(response, "cross-origin-resource-policy", corp);
}

/// Wildcard `frame-src` host expression derived from a bare preview `public_url`.
fn preview_frame_src(public_url: &str) -> String {
    let trimmed = public_url.trim_end_matches('/');
    match trimmed.split_once("://") {
        Some((scheme, authority))
            if !scheme.is_empty() && !authority.is_empty() && !authority.contains('/') =>
        {
            format!("{scheme}://*.{authority}")
        }
        _ => trimmed.to_owned(),
    }
}

/// Content-Security-Policy for the management origin: frames only the preview wildcard origin,
/// connects only to self, and cannot be framed.
pub fn management_csp(config: &kernel::Config) -> String {
    let frame_src = config
        .origins
        .iter()
        .find(|o| o.kind == kernel::config::OriginKind::Preview)
        .map_or_else(|| "'none'".to_owned(), |o| preview_frame_src(&o.public_url));
    format!(
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
         font-src 'self' data:; connect-src 'self'; frame-src {frame_src}; frame-ancestors 'none'; \
         base-uri 'none'; form-action 'self'; object-src 'none'"
    )
}

/// Apply [`preview_policy_with_corp`] with cross-origin CORP enabled only when not top-level.
pub fn preview_policy(response: &mut Response, management_url: &str, top_level: bool) {
    preview_policy_with_corp(response, management_url, top_level, !top_level);
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse};
    use serde_json::json;

    #[test]
    fn the_baseline_is_replaceable_and_owned_headers_are_never_applied() {
        for (name, _) in APP_BASELINE {
            assert!(ALLOWED.contains(&name), "{name}");
        }
        let mut h = HeaderMap::new();
        h.insert("cache-control", HeaderValue::from_static("no-cache"));
        let policy = json!({
            "Set-Cookie": "a=b",
            "cache-control": "public",
            "x-mw-release": "x@y",
            "access-control-allow-origin": "*",
            "X-Frame-Options": "DENY",
        });
        apply_policy(&mut h, &policy);
        assert_eq!(h.len(), 2, "{h:?}");
        assert_eq!(h["cache-control"], "no-cache");
        assert_eq!(h["x-frame-options"], "DENY");
        assert!(check_policy(policy.as_object().expect("object")).is_err());
    }

    #[test]
    fn preview_policy_with_corp_enforces_sandbox_and_corp_matrix() {
        for (top_level, cross_origin, want_corp) in [
            (false, true, "cross-origin"),
            (false, false, "same-origin"),
            (true, true, "same-origin"),
            (true, false, "same-origin"),
        ] {
            let mut resp = StatusCode::OK.into_response();
            preview_policy_with_corp(&mut resp, "https://console.example.com", top_level, cross_origin);
            let h = resp.headers();
            assert_eq!(h["cross-origin-resource-policy"], want_corp);
            assert_eq!(h["referrer-policy"], "no-referrer");
            assert_eq!(h["cache-control"], "no-store");
            assert_eq!(h["x-robots-tag"], "noindex");
            assert_eq!(h["x-content-type-options"], "nosniff");
            let csp = h["content-security-policy"].to_str().expect("csp");
            assert!(
                csp.ends_with("; sandbox allow-scripts allow-same-origin"),
                "{csp}"
            );
        }

        let mut framed = StatusCode::OK.into_response();
        preview_policy(&mut framed, "https://console.example.com", false);
        assert_eq!(framed.headers()["cross-origin-resource-policy"], "cross-origin");

        let mut top = StatusCode::OK.into_response();
        preview_policy(&mut top, "https://console.example.com", true);
        assert_eq!(top.headers()["cross-origin-resource-policy"], "same-origin");
    }
}
