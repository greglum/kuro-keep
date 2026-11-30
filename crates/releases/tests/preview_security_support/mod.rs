use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, Uri},
};
use http_body_util::BodyExt;
use kernel::sha256_hex;
use tower::ServiceExt;

use crate::support::{CONSOLE, Env, PREVIEW, Reply, env, release};

static SETUP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone)]
pub struct Minted {
    pub host: String,
    pub path: String,
}

pub async fn setup(apps: &[(&str, &str)]) -> Env {
    let _guard = SETUP_LOCK.lock().await;
    env(apps).await
}

pub async fn send_hdrs(e: &Env, method: &str, host: &str, path: &str, headers: HeaderMap) -> Reply {
    let uri: Uri = Uri::builder().path_and_query(path).build().expect("valid uri");
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", host)
        .body(Body::empty())
        .expect("request");
    for (k, v) in &headers {
        req.headers_mut().append(k.clone(), v.clone());
    }
    let res = e.router.clone().oneshot(req).await.expect("router response");
    let (parts, body) = res.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.expect("collect body").to_bytes(),
    }
}

pub fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.append(
            HeaderName::from_bytes(k.as_bytes()).expect("header name"),
            HeaderValue::from_str(v).expect("header value"),
        );
    }
    h
}

pub fn fetch(site: &str, mode: &str, dest: &str, cookie: Option<&str>) -> HeaderMap {
    let mut h = hdrs(&[
        ("sec-fetch-site", site),
        ("sec-fetch-mode", mode),
        ("sec-fetch-dest", dest),
    ]);
    if let Some(c) = cookie {
        h.insert("cookie", HeaderValue::from_str(c).expect("cookie header"));
    }
    h
}

pub async fn get(
    e: &Env,
    host: &str,
    path: &str,
    site: &str,
    mode: &str,
    dest: &str,
    cookie: Option<&str>,
) -> Reply {
    send_hdrs(e, "GET", host, path, fetch(site, mode, dest, cookie)).await
}

pub async fn create_preview(e: &Env, app: &str, rel: &str) -> Minted {
    let session = format!("management:{}:", e.operator);
    let body = serde_json::json!({ "app": app, "release": rel })
        .to_string()
        .into_bytes();
    let r = e
        .send(
            "POST",
            CONSOLE,
            "/api/v1/admin/previews",
            &[("x-test-session", &session), ("content-type", "application/json")],
            body,
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let body_json = r.json();
    let url = body_json["url"].as_str().expect("preview url");
    let rest = url.strip_prefix("https://").expect("https preview url");
    let (host, tail) = rest.split_once('/').expect("preview url slash");
    let label = host
        .strip_suffix(&format!(".{PREVIEW}"))
        .expect("preview subdomain");
    assert!(kernel::config::is_preview_label(label), "bad label: {label}");
    Minted {
        host: host.to_owned(),
        path: format!("/{tail}"),
    }
}

pub async fn stage_preview(e: &Env, app: &str, rel: &str, files: &[(&str, &[u8])]) -> Minted {
    {
        let _guard = SETUP_LOCK.lock().await;
        assert_eq!(
            e.upload(app, release(app, rel, files)).await.status,
            StatusCode::CREATED
        );
    }
    create_preview(e, app, rel).await
}

pub fn single_set_cookie(r: &Reply) -> String {
    let vals: Vec<&str> = r
        .headers
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().expect("utf8"))
        .collect();
    assert_eq!(vals.len(), 1, "expected 1 set-cookie header, got {vals:?}");
    vals[0].to_owned()
}

pub fn cookie_pair(sc: &str) -> String {
    sc.split(';').next().expect("cookie pair").to_owned()
}

pub async fn open(e: &Env, m: &Minted, site: &str, dest: &str) -> (Reply, String) {
    let r = get(e, &m.host, &m.path, site, "navigate", dest, None).await;
    assert_eq!(r.status, StatusCode::FOUND, "{:?}", r.body);
    let sc = single_set_cookie(&r);
    (r, sc)
}

pub async fn open_c(e: &Env, m: &Minted, site: &str, dest: &str) -> String {
    cookie_pair(&open(e, m, site, dest).await.1)
}

pub async fn egress_bytes(e: &Env, app: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT bytes FROM public_egress WHERE app_id = $1")
        .bind(app)
        .fetch_optional(&e.kernel.db)
        .await
        .expect("query public_egress")
}

pub async fn token_used(e: &Env, m: &Minted) -> bool {
    let token = m.path.strip_prefix("/_preview/").expect("token path");
    sqlx::query_scalar::<_, bool>("SELECT used_at IS NOT NULL FROM preview_tokens WHERE token_hash = $1")
        .bind(sha256_hex(token))
        .fetch_one(&e.kernel.db)
        .await
        .expect("query preview_tokens")
}

pub fn malformed_fetch_cases() -> Vec<(&'static str, HeaderMap)> {
    let (site, mode, dest) = ("sec-fetch-site", "sec-fetch-mode", "sec-fetch-dest");
    let mut cases: Vec<(&'static str, HeaderMap)> = vec![
        ("partial-1", hdrs(&[(dest, "document")])),
        ("partial-2", hdrs(&[(site, "cross-site"), (mode, "navigate")])),
        (
            "dup-site",
            hdrs(&[
                (site, "cross-site"),
                (site, "same-origin"),
                (mode, "no-cors"),
                (dest, "image"),
            ]),
        ),
        (
            "dup-dest",
            hdrs(&[
                (site, "cross-site"),
                (mode, "navigate"),
                (dest, "iframe"),
                (dest, "document"),
            ]),
        ),
        (
            "bad-iframe",
            hdrs(&[(site, "same-origin"), (mode, "navigate"), (dest, "iframe")]),
        ),
        (
            "worker",
            hdrs(&[(site, "cross-site"), (mode, "cors"), (dest, "worker")]),
        ),
        (
            "sw",
            hdrs(&[
                (site, "same-origin"),
                (mode, "no-cors"),
                (dest, "script"),
                ("service-worker", "script"),
            ]),
        ),
        (
            "comma-dest",
            hdrs(&[(site, "cross-site"), (mode, "no-cors"), (dest, "script, iframe")]),
        ),
        (
            "unknown-dest",
            hdrs(&[(site, "cross-site"), (mode, "no-cors"), (dest, "bogus")]),
        ),
    ];
    let mut bad_site = hdrs(&[(mode, "no-cors"), (dest, "image")]);
    bad_site.insert(site, HeaderValue::from_bytes(b"cross-site\xff").expect("bytes"));
    cases.push(("non-ascii-site", bad_site));
    let mut bad_dest = hdrs(&[(site, "none"), (mode, "navigate")]);
    bad_dest.insert(
        dest,
        HeaderValue::from_bytes("document\u{00e9}".as_bytes()).expect("bytes"),
    );
    cases.push(("non-ascii-dest", bad_dest));
    cases
}

pub fn assert_sandbox(r: &Reply) {
    let csp = r.header("content-security-policy");
    assert!(
        csp.ends_with("; sandbox allow-scripts allow-same-origin"),
        "{csp}"
    );
}

pub fn assert_ok(r: &Reply, body: &[u8], corp: &str) {
    assert_eq!((r.status, r.body.as_ref()), (StatusCode::OK, body));
    assert_eq!(r.header("cross-origin-resource-policy"), corp);
    assert_sandbox(r);
}

pub fn assert_denied(r: &Reply, ctx: &str) {
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{ctx}");
    assert_eq!(r.header("cross-origin-resource-policy"), "same-origin", "{ctx}");
    assert!(!r.headers.contains_key("access-control-allow-origin"), "{ctx}");
    assert!(!r.headers.contains_key("set-cookie"), "{ctx}");
    assert_sandbox(r);
}
