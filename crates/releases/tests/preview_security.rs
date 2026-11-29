//! Preview-origin security hardening against real PostgreSQL (MW_TEST_DATABASE_URL):
//! mode-bound cookies, Fetch Metadata isolation, sibling same-site subresource blocks,
//! non-navigation token probe protection, and cookieless CORS module imports.

mod support;

use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, Uri},
};
use http_body_util::BodyExt;
use kernel::sha256_hex;
use support::{CONSOLE, Env, PREVIEW, Reply, env, release, unique};
use tower::ServiceExt;

static SETUP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn setup(apps: &[(&str, &str)]) -> Env {
    let _guard = SETUP_LOCK.lock().await;
    env(apps).await
}

async fn send_hdrs(e: &Env, method: &str, host: &str, path: &str, headers: HeaderMap) -> Reply {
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

fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.append(
            HeaderName::from_bytes(k.as_bytes()).expect("header name"),
            HeaderValue::from_str(v).expect("header value"),
        );
    }
    h
}

fn fetch(site: &str, mode: &str, dest: &str, cookie: Option<&str>) -> HeaderMap {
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

async fn get(e: &Env, path: &str, site: &str, mode: &str, dest: &str, cookie: Option<&str>) -> Reply {
    send_hdrs(e, "GET", PREVIEW, path, fetch(site, mode, dest, cookie)).await
}

async fn create_preview(e: &Env, app: &str, rel: &str) -> String {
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
    r.json()["url"]
        .as_str()
        .expect("preview url")
        .strip_prefix(&format!("https://{PREVIEW}"))
        .expect("preview path")
        .to_owned()
}

async fn stage_preview(e: &Env, app: &str, rel: &str, files: &[(&str, &[u8])]) -> String {
    assert_eq!(
        e.upload(app, release(app, rel, files)).await.status,
        StatusCode::CREATED
    );
    create_preview(e, app, rel).await
}

fn single_set_cookie(r: &Reply) -> String {
    let vals: Vec<&str> = r
        .headers
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().expect("utf8"))
        .collect();
    assert_eq!(vals.len(), 1, "expected 1 set-cookie header, got {vals:?}");
    vals[0].to_owned()
}

fn cookie_pair(sc: &str) -> String {
    sc.split(';').next().expect("cookie pair").to_owned()
}

async fn open(e: &Env, path: &str, site: &str, dest: &str) -> (Reply, String) {
    let r = get(e, path, site, "navigate", dest, None).await;
    assert_eq!(r.status, StatusCode::FOUND, "{:?}", r.body);
    let sc = single_set_cookie(&r);
    (r, sc)
}

async fn open_c(e: &Env, path: &str, site: &str, dest: &str) -> String {
    cookie_pair(&open(e, path, site, dest).await.1)
}

async fn egress_bytes(e: &Env, app: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT bytes FROM public_egress WHERE app_id = $1")
        .bind(app)
        .fetch_optional(&e.kernel.db)
        .await
        .expect("query public_egress")
}

async fn token_used(e: &Env, preview_path: &str) -> bool {
    let token = preview_path.strip_prefix("/_preview/").expect("token path");
    sqlx::query_scalar::<_, bool>("SELECT used_at IS NOT NULL FROM preview_tokens WHERE token_hash = $1")
        .bind(sha256_hex(token))
        .fetch_one(&e.kernel.db)
        .await
        .expect("query preview_tokens")
}

fn assert_sandbox(r: &Reply, allow_same_origin: bool) {
    let csp = r.header("content-security-policy");
    assert!(csp.contains("sandbox allow-scripts"), "{csp}");
    assert_eq!(csp.contains("allow-same-origin"), allow_same_origin, "{csp}");
}

fn assert_ok(r: &Reply, body: &[u8], corp: &str, allow_same_origin: bool) {
    assert_eq!((r.status, r.body.as_ref()), (StatusCode::OK, body));
    assert_eq!(r.header("cross-origin-resource-policy"), corp);
    assert_sandbox(r, allow_same_origin);
}

fn assert_denied(r: &Reply, ctx: &str) {
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{ctx}");
    assert_eq!(r.header("cross-origin-resource-policy"), "same-origin", "{ctx}");
    assert!(!r.headers.contains_key("access-control-allow-origin"), "{ctx}");
    assert!(!r.headers.contains_key("set-cookie"), "{ctx}");
    assert_sandbox(r, false);
}

#[tokio::test]
async fn framed_lifecycle() {
    let (app, rel) = (unique("pf"), unique("rf"));
    let e = setup(&[(&app, "public")]).await;
    let files: &[(&str, &[u8])] = &[
        ("index.html", b"<html>framed</html>"),
        ("app.js", b"framed-js"),
        ("media/clip.bin", b"clip-bytes"),
    ];
    let p = stage_preview(&e, &app, &rel, files).await;

    let (consume, sc) = open(&e, &p, "cross-site", "iframe").await;
    assert_eq!(consume.header("location"), "/");
    assert_eq!(consume.header("cross-origin-resource-policy"), "cross-origin");
    assert_eq!(consume.header("clear-site-data"), "\"storage\", \"cache\"");
    assert_sandbox(&consume, false);
    assert!(sc.starts_with("__Host-mw_preview_frame="), "{sc}");
    for attr in ["HttpOnly", "Secure", "SameSite=None", "Partitioned"] {
        assert!(sc.contains(attr), "missing {attr} in {sc}");
    }

    let c = cookie_pair(&sc);
    let doc = get(&e, "/", "cross-site", "navigate", "iframe", Some(&c)).await;
    assert_ok(&doc, b"<html>framed</html>", "cross-origin", false);
    assert_eq!(doc.header("x-mw-release"), format!("{app}@{rel}"));

    let pinned_js = format!("/_r/{rel}/app.js");
    for (path, dest, want) in [
        (pinned_js.as_str(), "script", b"framed-js".as_ref()),
        ("/media/clip.bin", "image", b"clip-bytes".as_ref()),
    ] {
        let r = get(&e, path, "cross-site", "no-cors", dest, Some(&c)).await;
        assert_ok(&r, want, "cross-origin", false);
        assert!(!r.headers.contains_key("access-control-allow-origin"));
    }

    e.handle.flush().await;
    assert_eq!(egress_bytes(&e, &app).await, None);
}

#[tokio::test]
async fn top_level_lifecycle() {
    let (app, rel) = (unique("pt"), unique("rt"));
    let e = setup(&[(&app, "public")]).await;
    let files: &[(&str, &[u8])] = &[
        ("index.html", b"<html>top</html>"),
        ("app.js", b"top-js"),
        ("media/clip.bin", b"top-clip"),
    ];
    let p = stage_preview(&e, &app, &rel, files).await;

    let (consume, sc) = open(&e, &p, "none", "document").await;
    assert_eq!(consume.header("location"), "/");
    assert_eq!(consume.header("cross-origin-resource-policy"), "same-origin");
    assert_eq!(consume.header("clear-site-data"), "\"storage\", \"cache\"");
    assert_sandbox(&consume, true);
    assert!(sc.starts_with("__Host-mw_preview="), "{sc}");
    for attr in ["HttpOnly", "Secure", "SameSite=Lax"] {
        assert!(sc.contains(attr), "missing {attr} in {sc}");
    }
    assert!(!sc.contains("Partitioned"), "{sc}");

    let c = cookie_pair(&sc);
    let doc = get(&e, "/", "same-origin", "navigate", "document", Some(&c)).await;
    assert_ok(&doc, b"<html>top</html>", "same-origin", true);

    let pinned_js = format!("/_r/{rel}/app.js");
    for (path, mode, dest, want) in [
        (pinned_js.as_str(), "cors", "script", b"top-js".as_ref()),
        ("/media/clip.bin", "no-cors", "image", b"top-clip".as_ref()),
    ] {
        let r = get(&e, path, "same-origin", mode, dest, Some(&c)).await;
        assert_ok(&r, want, "same-origin", false);
        assert!(!r.headers.contains_key("access-control-allow-origin"));
    }
}

#[tokio::test]
async fn sibling_same_site_subresource_block() {
    let (pub_app, prot_app) = (unique("sspub"), unique("ssprot"));
    let (r_pub, r_prot) = (unique("rspub"), unique("rsprot"));
    let e = setup(&[(&pub_app, "public"), (&prot_app, "protected")]).await;
    let files: &[(&str, &[u8])] = &[
        ("index.html", b"<html>secret</html>"),
        ("app.js", b"secret-js"),
        ("media/clip.bin", b"secret-media"),
    ];

    let pub_top_c = open_c(
        &e,
        &stage_preview(&e, &pub_app, &r_pub, files).await,
        "none",
        "document",
    )
    .await;
    let pub_frm_c = open_c(
        &e,
        &create_preview(&e, &pub_app, &r_pub).await,
        "cross-site",
        "iframe",
    )
    .await;
    let prot_top_c = open_c(
        &e,
        &stage_preview(&e, &prot_app, &r_prot, files).await,
        "none",
        "document",
    )
    .await;
    let prot_frm_c = open_c(
        &e,
        &create_preview(&e, &prot_app, &r_prot).await,
        "cross-site",
        "iframe",
    )
    .await;

    for (rel, cookies) in [
        (
            r_pub.as_str(),
            [Some(pub_top_c.as_str()), Some(pub_frm_c.as_str()), None],
        ),
        (
            r_prot.as_str(),
            [Some(prot_top_c.as_str()), Some(prot_frm_c.as_str()), None],
        ),
    ] {
        let pinned = format!("/_r/{rel}/app.js");
        for cookie in cookies {
            for (path, mode, dest) in [
                (pinned.as_str(), "no-cors", "script"),
                (pinned.as_str(), "cors", "script"),
                ("/media/clip.bin", "no-cors", "image"),
                ("/", "no-cors", "image"),
            ] {
                assert_denied(
                    &get(&e, path, "same-site", mode, dest, cookie).await,
                    &format!("{rel} {path}"),
                );
            }
        }
    }

    e.handle.flush().await;
    assert_eq!(egress_bytes(&e, &pub_app).await, None);
    assert_eq!(egress_bytes(&e, &prot_app).await, None);
}

#[tokio::test]
async fn cross_mode_cookie_isolation() {
    let (prot, pub_app) = (unique("cmprot"), unique("cmpub"));
    let (r_prot, r_pub) = (unique("rcmp"), unique("rcmu"));
    let e = setup(&[(&prot, "protected"), (&pub_app, "public")]).await;
    let files: &[(&str, &[u8])] = &[("index.html", b"<html>iso</html>"), ("app.js", b"iso-js")];

    let top_c = open_c(
        &e,
        &stage_preview(&e, &prot, &r_prot, files).await,
        "none",
        "document",
    )
    .await;
    let frame_c = open_c(
        &e,
        &create_preview(&e, &prot, &r_prot).await,
        "cross-site",
        "iframe",
    )
    .await;
    let pub_frame_c = open_c(
        &e,
        &stage_preview(&e, &pub_app, &r_pub, files).await,
        "cross-site",
        "iframe",
    )
    .await;

    let p_prot = format!("/_r/{r_prot}/app.js");
    let p_pub = format!("/_r/{r_pub}/app.js");
    for (path, site, mode, dest, cookie) in [
        ("/", "cross-site", "navigate", "iframe", top_c.as_str()),
        (p_prot.as_str(), "cross-site", "no-cors", "script", top_c.as_str()),
        ("/", "same-origin", "navigate", "document", frame_c.as_str()),
        (
            p_prot.as_str(),
            "same-origin",
            "no-cors",
            "script",
            frame_c.as_str(),
        ),
        (
            p_pub.as_str(),
            "same-origin",
            "no-cors",
            "script",
            pub_frame_c.as_str(),
        ),
    ] {
        assert_denied(&get(&e, path, site, mode, dest, Some(cookie)).await, path);
    }

    let top_val = top_c.split_once('=').expect("top kv").1;
    let frame_val = frame_c.split_once('=').expect("frame kv").1;
    let fake_frame = format!("__Host-mw_preview_frame={top_val}");
    let fake_top = format!("__Host-mw_preview={frame_val}");

    assert_denied(
        &get(&e, "/", "cross-site", "navigate", "iframe", Some(&fake_frame)).await,
        "swap frame",
    );
    assert_denied(
        &get(&e, "/", "same-origin", "navigate", "document", Some(&fake_top)).await,
        "swap top",
    );
}

#[tokio::test]
async fn simultaneous_console_iframe_and_new_tab_preview() {
    let (app, rel_a, rel_b) = (unique("sim"), unique("ra"), unique("rb"));
    let e = setup(&[(&app, "protected")]).await;
    let p_a = stage_preview(
        &e,
        &app,
        &rel_a,
        &[("index.html", b"<html>a</html>"), ("media/clip.bin", b"media-a")],
    )
    .await;
    let p_b = stage_preview(
        &e,
        &app,
        &rel_b,
        &[("index.html", b"<html>b</html>"), ("media/clip.bin", b"media-b")],
    )
    .await;

    let both = format!(
        "{}; {}",
        open_c(&e, &p_a, "none", "document").await,
        open_c(&e, &p_b, "cross-site", "iframe").await
    );

    let doc_a = get(&e, "/", "same-origin", "navigate", "document", Some(&both)).await;
    assert_ok(&doc_a, b"<html>a</html>", "same-origin", true);
    assert_eq!(doc_a.header("x-mw-release"), format!("{app}@{rel_a}"));

    let media_a = get(
        &e,
        "/media/clip.bin",
        "same-origin",
        "no-cors",
        "image",
        Some(&both),
    )
    .await;
    assert_ok(&media_a, b"media-a", "same-origin", false);
    assert_eq!(media_a.header("x-mw-release"), format!("{app}@{rel_a}"));

    let doc_b = get(&e, "/", "cross-site", "navigate", "iframe", Some(&both)).await;
    assert_ok(&doc_b, b"<html>b</html>", "cross-origin", false);
    assert_eq!(doc_b.header("x-mw-release"), format!("{app}@{rel_b}"));

    let media_b = get(
        &e,
        "/media/clip.bin",
        "cross-site",
        "no-cors",
        "image",
        Some(&both),
    )
    .await;
    assert_ok(&media_b, b"media-b", "cross-origin", false);
    assert_eq!(media_b.header("x-mw-release"), format!("{app}@{rel_b}"));
}

#[tokio::test]
async fn non_navigation_token_probe_preserves_token_for_operator() {
    let (app, rel) = (unique("probe"), unique("rp"));
    let e = setup(&[(&app, "public")]).await;
    let p = stage_preview(&e, &app, &rel, &[("index.html", b"<html>ok</html>")]).await;

    let absent = send_hdrs(&e, "GET", PREVIEW, &p, HeaderMap::new()).await;
    assert_denied(&absent, "absent-probe");
    assert!(absent.headers.get("set-cookie").is_none());
    assert!(!token_used(&e, &p).await);

    assert_denied(
        &get(&e, &p, "cross-site", "no-cors", "image", None).await,
        "probe",
    );
    assert!(!token_used(&e, &p).await);

    let (consume, sc) = open(&e, &p, "cross-site", "iframe").await;
    assert_eq!(consume.status, StatusCode::FOUND);
    assert!(sc.starts_with("__Host-mw_preview_frame="), "{sc}");
    assert!(token_used(&e, &p).await);
}

#[tokio::test]
async fn malformed_partial_duplicate_and_non_ascii_fetch_metadata_rejected() {
    let (app, rel) = (unique("badmeta"), unique("rbm"));
    let e = setup(&[(&app, "public")]).await;
    let files: &[(&str, &[u8])] = &[("index.html", b"<html>ok</html>"), ("app.js", b"ok-js")];
    let active_p = stage_preview(&e, &app, &rel, files).await;
    let unused_p = create_preview(&e, &app, &rel).await;
    let frame_c = open_c(&e, &active_p, "cross-site", "iframe").await;

    let (site, mode, dest) = ("sec-fetch-site", "sec-fetch-mode", "sec-fetch-dest");
    let mut cases: Vec<(&str, HeaderMap)> = vec![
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

    let pinned_js = format!("/_r/{rel}/app.js");
    for (label, base) in cases {
        for path in [unused_p.as_str(), "/", pinned_js.as_str()] {
            let mut h = base.clone();
            if path == "/" {
                h.insert("cookie", HeaderValue::from_str(&frame_c).expect("cookie"));
            }
            assert_denied(
                &send_hdrs(&e, "GET", PREVIEW, path, h).await,
                &format!("{label} {path}"),
            );
        }
    }

    assert!(!token_used(&e, &unused_p).await);
    e.handle.flush().await;
    assert_eq!(egress_bytes(&e, &app).await, None);
}

#[tokio::test]
async fn cookieless_cors_module_import() {
    let (pub_app, prot_app) = (unique("corspub"), unique("corsprot"));
    let (r_pub, r_prot) = (unique("rcorsp"), unique("rcorsx"));
    let e = setup(&[(&pub_app, "public"), (&prot_app, "protected")]).await;
    let pub_js = b"export const v = 1;";
    let prot_js = b"export const v = 2;";
    let pub_p = stage_preview(
        &e,
        &pub_app,
        &r_pub,
        &[("index.html", b"<html>pub</html>"), ("app.js", pub_js)],
    )
    .await;
    let prot_p = stage_preview(
        &e,
        &prot_app,
        &r_prot,
        &[("index.html", b"<html>prot</html>"), ("app.js", prot_js)],
    )
    .await;

    open(&e, &pub_p, "cross-site", "iframe").await;
    open(&e, &prot_p, "cross-site", "iframe").await;

    let ok = get(
        &e,
        &format!("/_r/{r_pub}/app.js"),
        "cross-site",
        "cors",
        "script",
        None,
    )
    .await;
    assert_ok(&ok, pub_js, "cross-origin", false);
    assert_eq!(ok.header("access-control-allow-origin"), "*");

    assert_denied(
        &get(
            &e,
            &format!("/_r/{r_prot}/app.js"),
            "cross-site",
            "cors",
            "script",
            None,
        )
        .await,
        "protected cors",
    );

    e.handle.flush().await;
    assert_eq!(egress_bytes(&e, &pub_app).await, Some(pub_js.len() as i64));
    assert_eq!(egress_bytes(&e, &prot_app).await, None);
}
