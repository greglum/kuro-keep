use super::*;
use axum::http::HeaderValue;
use serde_json::json;

#[test]
fn preview_policy_and_pinned_cors() {
    let mut r = StatusCode::OK.into_response();
    apply_preview_policy(&mut r, "https://console.example.com///", false, true);
    let csp = r.headers()["content-security-policy"].to_str().expect("csp");
    assert!(csp.contains("frame-ancestors https://console.example.com;") && !csp.contains("com/;"));
    assert!(csp.ends_with("; sandbox allow-scripts allow-same-origin"));
    assert_eq!(r.headers()["cross-origin-resource-policy"], "cross-origin");
    apply_pinned_cors(&mut r, true);
    assert_eq!(r.headers()["access-control-allow-origin"], "*");

    let mut top = StatusCode::OK.into_response();
    apply_preview_policy(&mut top, "https://console.example.com/", true, false);
    assert!(
        top.headers()["content-security-policy"]
            .to_str()
            .expect("csp")
            .ends_with("allow-same-origin")
    );
    assert_eq!(top.headers()["cross-origin-resource-policy"], "same-origin");
    apply_pinned_cors(&mut top, false);
    assert!(!top.headers().contains_key("access-control-allow-origin"));
}

#[test]
fn label_derivation_origin_url_and_single_cookie_parsing() {
    let h1 = sha256_hex("tok1");
    let h2 = sha256_hex("tok2");
    let l1 = preview_label_for_token_hash(&h1);
    let l2 = preview_label_for_token_hash(&h2);
    assert!(kernel::config::is_preview_label(&l1), "{l1}");
    assert_ne!(l1, l2);
    assert_eq!(
        preview_origin_url("https://preview.example.test/", &l1).as_deref(),
        Some(format!("https://{l1}.preview.example.test").as_str())
    );
    assert_eq!(
        preview_origin_url("http://preview.localhost:8080/", &l1).as_deref(),
        Some(format!("http://{l1}.preview.localhost:8080").as_str())
    );
    assert!(preview_origin_url("https://preview.example.test/sub", &l1).is_none());

    assert_ne!(
        PreviewMode::TopLevel.hash(&l1, "t"),
        PreviewMode::Framed.hash(&l1, "t")
    );
    assert_ne!(
        PreviewMode::Framed.hash(&l1, "t"),
        PreviewMode::Framed.hash(&l2, "t")
    );
    assert!(PreviewMode::Framed.hash(&l1, "t").starts_with(&format!("{l1}:")));

    let cfg: Config = serde_json::from_value(json!({
        "listen": "127.0.0.1:0",
        "database_url": "env:UNUSED",
        "artifacts_dir": "/tmp/a",
        "staging_dir": "/tmp/s",
        "console_dir": "/tmp/c",
        "connection_secrets_dir": "/tmp/cs",
        "dev_insecure_cookies": false,
        "oidc": { "issuer": "https://issuer.example.test", "client_id": "c" },
        "origins": [
            { "host": "console.example.test", "kind": "management", "public_url": "https://console.example.test" }
        ]
    }))
    .expect("sample config");

    let mut single = HeaderMap::new();
    single.insert(
        "cookie",
        HeaderValue::from_static("other=1; __Host-mw_preview_frame=abc"),
    );
    assert_eq!(
        parse_preview_cookie(&single, &cfg),
        Ok(Some((PreviewMode::Framed, "abc")))
    );

    let mut dual = HeaderMap::new();
    dual.insert(
        "cookie",
        HeaderValue::from_static("__Host-mw_preview=a; __Host-mw_preview_frame=b"),
    );
    assert_eq!(parse_preview_cookie(&dual, &cfg), Err(()));

    let mut dup = HeaderMap::new();
    dup.insert(
        "cookie",
        HeaderValue::from_static("__Host-mw_preview_frame=a; __Host-mw_preview_frame=b"),
    );
    assert_eq!(parse_preview_cookie(&dup, &cfg), Err(()));
}

#[test]
fn fetch_meta_and_policies_enforce_mode_isolation() {
    let m = FetchMeta::Present;
    assert_eq!(parse_fetch_meta(&HeaderMap::new()), Ok(FetchMeta::Absent));
    let mut h = HeaderMap::new();
    h.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
    assert_eq!(parse_fetch_meta(&h), Err(()));
    h.insert("sec-fetch-mode", HeaderValue::from_static("no-cors"));
    h.insert("sec-fetch-dest", HeaderValue::from_static("image"));
    assert_eq!(parse_fetch_meta(&h), Ok(m("cross-site", "no-cors", "image")));
    h.append("sec-fetch-site", HeaderValue::from_static("same-origin"));
    assert_eq!(parse_fetch_meta(&h), Err(()));

    assert!(consume_policy(FetchMeta::Absent).is_none());
    assert_eq!(
        consume_policy(m("none", "navigate", "document")),
        Some((PreviewMode::TopLevel, true, false))
    );
    assert_eq!(
        consume_policy(m("same-site", "navigate", "iframe")),
        Some((PreviewMode::Framed, false, true))
    );
    assert!(consume_policy(m("same-origin", "navigate", "iframe")).is_none());
    assert!(serve_policy(FetchMeta::Absent, false).is_some());
    assert!(serve_policy(FetchMeta::Absent, true).is_none());
    assert!(serve_policy(m("same-site", "no-cors", "script"), false).is_none());
    assert!(serve_policy(m("cross-site", "no-cors", "image"), false).is_none());
    assert!(serve_policy(m("cross-site", "no-cors", "image"), true).is_none());
    assert!(serve_policy(m("cross-site", "cors", "script"), true).is_none());
    assert!(serve_policy(m("cross-site", "cors", "script"), false).is_some());
    assert!(serve_policy(m("same-origin", "no-cors", "image"), true).is_some());
    assert!(serve_policy(m("cross-site", "cors", "worker"), false).is_none());
    assert!(serve_policy(m("cross-site", "no-cors", "bogus"), false).is_none());
    let mut comma = HeaderMap::new();
    comma.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
    comma.insert("sec-fetch-mode", HeaderValue::from_static("no-cors"));
    comma.insert("sec-fetch-dest", HeaderValue::from_static("script, iframe"));
    assert_eq!(parse_fetch_meta(&comma), Err(()));
    let framed = serve_policy(m("cross-site", "navigate", "iframe"), true).expect("framed");
    assert_eq!(framed.flags(StatusCode::FOUND, false), (false, true));
    assert_eq!(framed.flags(StatusCode::NOT_FOUND, false), (false, false));
}
