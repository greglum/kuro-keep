//! Response headers on app and preview origins. An app's `header_policy` is operator
//! configuration: a flat JSON object of header name to string value, e.g.
//! `{"content-security-policy": "default-src 'self'", "x-frame-options": "DENY"}`.
//! Headers this crate owns for correctness or session safety cannot be overridden by it. The
//! server adds a baseline (`nosniff`, a referrer policy, `frame-ancestors 'none'`) to every
//! app-origin response where this policy sets none (server/src/management_headers.rs).

use axum::{
    http::{HeaderMap, HeaderName, HeaderValue},
    response::Response,
};
use serde_json::Value;

const RESERVED: &[&str] = &[
    "set-cookie",
    "content-type",
    "content-length",
    "content-range",
    "content-encoding",
    "transfer-encoding",
    "etag",
    "location",
    "cache-control",
    "accept-ranges",
    "connection",
];

pub fn policy_header_allowed(name: &str) -> bool {
    !RESERVED.contains(&name) && !name.starts_with("x-mw-") && !name.starts_with("access-control-")
}

/// Apply the policy to a response, skipping invalid or reserved entries. A header the serving
/// code already set (the manifest's `cross-origin-resource-policy` exception) is kept.
pub fn apply_policy(headers: &mut HeaderMap, policy: &Value) {
    let Some(map) = policy.as_object() else { return };
    for (k, v) in map {
        let name = k.to_ascii_lowercase();
        if !policy_header_allowed(&name) {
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
/// Framed (the console's `sandbox="allow-scripts"` iframe) the document keeps an opaque origin.
/// A top-level visit (`top_level`, from `Sec-Fetch-Dest: document`) adds `allow-same-origin`:
/// a top-level opaque document sends no cookie on its own subresource requests, so its stable
/// paths (`/images/...`) could never load. The preview cookie stays `HttpOnly`, `connect-src
/// 'none'` still blocks every script request, and service-worker scripts are refused
/// ([`crate::preview`]), so the origin gains no API and no persistent control.
pub fn preview_policy(response: &mut Response, management_url: &str, top_level: bool) {
    let sandbox = if top_level {
        "sandbox allow-scripts allow-same-origin"
    } else {
        "sandbox allow-scripts"
    };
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
    // The sandboxed document has an opaque origin, which `same-site` would block.
    set(response, "cross-origin-resource-policy", "cross-origin");
}
