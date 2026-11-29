use super::*;
use axum::http::HeaderValue;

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
    assert_ne!(PreviewMode::TopLevel.hash("t"), PreviewMode::Framed.hash("t"));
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
