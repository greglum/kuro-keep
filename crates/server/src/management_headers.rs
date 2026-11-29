//! Fixed security headers on every management-origin response: console files, `/api/v1` and
//! `/auth`. App-origin responses, `/_mw/*` and refusals included, get a small baseline that the
//! app's operator-set `header_policy` can replace (`releases::headers::app_baseline`). Preview
//! responses that bypass `releases::preview::serve` (such as health checks, wrong-origin 404s,
//! admission 503s, and timeouts) get `releases::headers::preview_baseline` plus HSTS when TLS is on.

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue},
    middleware::Next,
    response::Response,
};
use kernel::{Config, config::OriginKind, context::RequestCtx};

#[derive(Clone)]
pub struct Policy {
    management: Arc<Vec<(HeaderName, HeaderValue)>>,
    hsts: Option<HeaderValue>,
}

const HSTS_VALUE: &str = "max-age=63072000; includeSubDomains";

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

/// The header set for this deployment. The console frames only the preview origin (and its
/// ephemeral per-preview subdomains), connects only to its own origin, and is never framed itself.
/// A value that is not a valid header (a preview `public_url` with control characters, say) stops
/// startup instead of silently dropping the CSP.
pub fn policy(config: &Config) -> Result<Policy, String> {
    let frame_src = config
        .origins
        .iter()
        .find(|o| o.kind == OriginKind::Preview)
        .map_or_else(|| "'none'".to_owned(), |o| preview_frame_src(&o.public_url));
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
    let hsts = if config.secure_cookies() {
        headers.push(("strict-transport-security", HSTS_VALUE.to_owned()));
        Some(HeaderValue::from_static(HSTS_VALUE))
    } else {
        None
    };
    let management = headers
        .into_iter()
        .map(|(k, v)| {
            HeaderValue::from_str(&v)
                .map(|v| (HeaderName::from_static(k), v))
                .map_err(|_| {
                    format!(
                        "management header {k} is not a valid header value; check the preview origin's public_url"
                    )
                })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Policy {
        management: Arc::new(management),
        hsts,
    })
}

fn secure(kind: Option<OriginKind>, policy: &Policy, h: &mut HeaderMap) {
    match kind {
        Some(OriginKind::Management) => {
            for (name, value) in policy.management.iter() {
                h.insert(name.clone(), value.clone());
            }
        }
        Some(OriginKind::App) => releases::headers::app_baseline(h),
        Some(OriginKind::Preview) => {
            releases::headers::preview_baseline(h);
            if let Some(hsts) = &policy.hsts {
                h.entry(HeaderName::from_static("strict-transport-security"))
                    .or_insert_with(|| hsts.clone());
            }
        }
        None => {}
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
    use axum::{body::Body, http::StatusCode, response::IntoResponse};
    use serde_json::json;
    use tower::ServiceExt;

    fn get<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
        h.get(name).and_then(|v| v.to_str().ok())
    }

    fn test_policy(with_hsts: bool) -> Policy {
        Policy {
            management: Arc::new(vec![(
                HeaderName::from_static("x-frame-options"),
                HeaderValue::from_static("DENY"),
            )]),
            hsts: with_hsts.then(|| HeaderValue::from_static(HSTS_VALUE)),
        }
    }

    #[test]
    fn app_origin_gets_baseline_that_operator_policy_overrides() {
        let policy = test_policy(true);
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
    }

    #[test]
    fn preview_origin_gets_fail_closed_baseline_without_overwriting_preview_policy() {
        // Short-circuited responses get the full preview baseline (plus HSTS when enabled).
        let mut bare_tls = HeaderMap::new();
        secure(Some(OriginKind::Preview), &test_policy(true), &mut bare_tls);
        assert_eq!(get(&bare_tls, "x-content-type-options"), Some("nosniff"));
        assert_eq!(get(&bare_tls, "referrer-policy"), Some("no-referrer"));
        assert_eq!(get(&bare_tls, "x-robots-tag"), Some("noindex"));
        assert_eq!(get(&bare_tls, "cache-control"), Some("no-store"));
        assert_eq!(
            get(&bare_tls, "content-security-policy"),
            Some("default-src 'none'; frame-ancestors 'none'")
        );
        assert_eq!(
            get(&bare_tls, "cross-origin-resource-policy"),
            Some("same-origin")
        );
        assert_eq!(get(&bare_tls, "strict-transport-security"), Some(HSTS_VALUE));

        // When secure cookies / TLS are disabled, HSTS stays omitted.
        let mut bare_plain = HeaderMap::new();
        secure(Some(OriginKind::Preview), &test_policy(false), &mut bare_plain);
        assert_eq!(get(&bare_plain, "strict-transport-security"), None);
        assert_eq!(
            get(&bare_plain, "content-security-policy"),
            Some("default-src 'none'; frame-ancestors 'none'")
        );

        // Responses produced by `preview::serve` retain their framing CSP and CORP.
        let mut served = StatusCode::OK.into_response();
        releases::headers::preview_policy(&mut served, "https://console.example.com", false);
        secure(
            Some(OriginKind::Preview),
            &test_policy(true),
            served.headers_mut(),
        );
        let csp = get(served.headers(), "content-security-policy").expect("csp header");
        assert!(csp.contains("frame-ancestors https://console.example.com;"));
        assert!(csp.ends_with("; sandbox allow-scripts allow-same-origin"));
        assert_eq!(
            get(served.headers(), "cross-origin-resource-policy"),
            Some("cross-origin")
        );
        assert_eq!(
            get(served.headers(), "strict-transport-security"),
            Some(HSTS_VALUE)
        );
    }

    #[tokio::test]
    async fn preview_short_circuits_carry_baseline_headers_through_middleware() {
        let dir = std::env::temp_dir().join(format!("kg-preview-hdrs-{}", std::process::id()));
        let cfg: kernel::Config = serde_json::from_value(json!({
            "listen": "127.0.0.1:0",
            "database_url": "env:MW_TEST_UNUSED",
            "artifacts_dir": dir.join("artifacts"),
            "staging_dir": dir.join("staging"),
            "console_dir": &dir,
            "connection_secrets_dir": &dir,
            "dev_insecure_cookies": true,
            "oidc": { "issuer": "http://127.0.0.1:9", "client_id": "test" },
            "origins": [
                { "host": "console.localhost", "kind": "management", "public_url": "http://console.localhost" },
                { "host": "preview.localhost", "kind": "preview", "public_url": "http://preview.localhost" }
            ]
        }))
        .expect("config json");
        cfg.validate().expect("valid config");
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .expect("lazy pool");
        let kernel = kernel::Kernel {
            config: Arc::new(cfg),
            db,
        };
        let router =
            crate::wrap_origin_layers(crate::health::router(), kernel, crate::admission::Slots::new(4))
                .expect("wrap_origin_layers");

        for (uri, want_status) in [
            ("/healthz", StatusCode::OK),
            ("/api/v1/me", StatusCode::NOT_FOUND),
        ] {
            let res = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(axum::http::header::HOST, "preview.localhost")
                        .body(Body::empty())
                        .expect("req"),
                )
                .await
                .expect("router");
            assert_eq!(res.status(), want_status, "{uri}");
            assert_eq!(get(res.headers(), "x-content-type-options"), Some("nosniff"));
            assert_eq!(get(res.headers(), "referrer-policy"), Some("no-referrer"));
            assert_eq!(get(res.headers(), "x-robots-tag"), Some("noindex"));
            assert_eq!(get(res.headers(), "cache-control"), Some("no-store"));
            assert_eq!(
                get(res.headers(), "content-security-policy"),
                Some("default-src 'none'; frame-ancestors 'none'")
            );
            assert_eq!(
                get(res.headers(), "cross-origin-resource-policy"),
                Some("same-origin")
            );
        }
    }

    #[test]
    fn management_policy_sets_wildcard_preview_frame_src() {
        let dir = std::env::temp_dir().join("kg-mgmt-hdrs");
        let mk = |origins: serde_json::Value| -> Policy {
            let cfg: kernel::Config = serde_json::from_value(json!({
                "listen": "127.0.0.1:0",
                "database_url": "env:MW_TEST_UNUSED",
                "artifacts_dir": dir.join("a"),
                "staging_dir": dir.join("s"),
                "console_dir": &dir,
                "connection_secrets_dir": &dir,
                "dev_insecure_cookies": origins.to_string().contains("http://"),
                "oidc": { "issuer": if origins.to_string().contains("http://") { "http://issuer.localhost" } else { "https://issuer.example.test" }, "client_id": "test" },
                "origins": origins
            }))
            .expect("cfg");
            cfg.validate().expect("valid");
            policy(&cfg).expect("policy")
        };

        let https_p = mk(json!([
            { "host": "console.example.test", "kind": "management", "public_url": "https://console.example.test" },
            { "host": "preview.example.test", "kind": "preview", "public_url": "https://preview.example.test" }
        ]));
        let mut h = HeaderMap::new();
        secure(Some(OriginKind::Management), &https_p, &mut h);
        assert!(
            get(&h, "content-security-policy")
                .expect("csp")
                .contains("frame-src https://*.preview.example.test;")
        );

        let local_p = mk(json!([
            { "host": "console.localhost", "kind": "management", "public_url": "http://console.localhost:8080" },
            { "host": "preview.localhost", "kind": "preview", "public_url": "http://preview.localhost:8080" }
        ]));
        let mut h2 = HeaderMap::new();
        secure(Some(OriginKind::Management), &local_p, &mut h2);
        assert!(
            get(&h2, "content-security-policy")
                .expect("csp")
                .contains("frame-src http://*.preview.localhost:8080;")
        );

        let none_p = mk(json!([
            { "host": "console.example.test", "kind": "management", "public_url": "https://console.example.test" }
        ]));
        let mut h3 = HeaderMap::new();
        secure(Some(OriginKind::Management), &none_p, &mut h3);
        assert!(
            get(&h3, "content-security-policy")
                .expect("csp")
                .contains("frame-src 'none';")
        );
    }
}
