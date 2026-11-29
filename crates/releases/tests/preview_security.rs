//! Preview-origin security hardening against real PostgreSQL (MW_TEST_DATABASE_URL):
//! per-preview ephemeral subdomains, host-bound tokens and cookies, Fetch Metadata isolation,
//! ambiguous cookie rejection, and cookieless CORS module imports.

mod preview_security_support;
mod support;

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use preview_security_support::*;
use support::{PREVIEW, unique};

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
    assert_sandbox(&consume);
    assert!(sc.starts_with("__Host-mw_preview_frame="), "{sc}");
    for attr in ["HttpOnly", "Secure", "SameSite=None", "Partitioned"] {
        assert!(sc.contains(attr), "missing {attr} in {sc}");
    }

    let c = cookie_pair(&sc);
    let doc = get(&e, &p.host, "/", "cross-site", "navigate", "iframe", Some(&c)).await;
    assert_ok(&doc, b"<html>framed</html>", "cross-origin");
    assert_eq!(doc.header("x-mw-release"), format!("{app}@{rel}"));
    assert_denied(
        &get(&e, PREVIEW, "/", "cross-site", "navigate", "iframe", Some(&c)).await,
        "bare preview host rejected",
    );

    let pinned_js = format!("/_r/{rel}/app.js");
    for (path, mode, dest, want) in [
        (pinned_js.as_str(), "cors", "script", b"framed-js".as_ref()),
        ("/media/clip.bin", "no-cors", "image", b"clip-bytes".as_ref()),
    ] {
        let r = get(&e, &p.host, path, "same-origin", mode, dest, Some(&c)).await;
        assert_ok(&r, want, "same-origin");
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
    assert_sandbox(&consume);
    assert!(sc.starts_with("__Host-mw_preview="), "{sc}");
    for attr in ["HttpOnly", "Secure", "SameSite=Lax"] {
        assert!(sc.contains(attr), "missing {attr} in {sc}");
    }
    assert!(!sc.contains("Partitioned"), "{sc}");

    let c = cookie_pair(&sc);
    let doc = get(&e, &p.host, "/", "same-origin", "navigate", "document", Some(&c)).await;
    assert_ok(&doc, b"<html>top</html>", "same-origin");
    assert_denied(
        &get(&e, PREVIEW, "/", "same-origin", "navigate", "document", Some(&c)).await,
        "bare preview host top denied",
    );

    let pinned_js = format!("/_r/{rel}/app.js");
    for (path, mode, dest, want) in [
        (pinned_js.as_str(), "cors", "script", b"top-js".as_ref()),
        ("/media/clip.bin", "no-cors", "image", b"top-clip".as_ref()),
    ] {
        let r = get(&e, &p.host, path, "same-origin", mode, dest, Some(&c)).await;
        assert_ok(&r, want, "same-origin");
        assert!(!r.headers.contains_key("access-control-allow-origin"));
    }
}

#[tokio::test]
async fn sibling_same_site_and_cross_site_cookie_subresources_blocked() {
    let (pub_app, prot_app) = (unique("sspub"), unique("ssprot"));
    let (r_pub, r_prot) = (unique("rspub"), unique("rsprot"));
    let e = setup(&[(&pub_app, "public"), (&prot_app, "protected")]).await;
    let files: &[(&str, &[u8])] = &[
        ("index.html", b"<html>secret</html>"),
        ("app.js", b"secret-js"),
        ("media/clip.bin", b"secret-media"),
    ];

    let m_pub_top = stage_preview(&e, &pub_app, &r_pub, files).await;
    let m_pub_frm = create_preview(&e, &pub_app, &r_pub).await;
    let m_prot_top = stage_preview(&e, &prot_app, &r_prot, files).await;
    let m_prot_frm = create_preview(&e, &prot_app, &r_prot).await;

    let pub_top_c = open_c(&e, &m_pub_top, "none", "document").await;
    let pub_frm_c = open_c(&e, &m_pub_frm, "cross-site", "iframe").await;
    let prot_top_c = open_c(&e, &m_prot_top, "none", "document").await;
    let prot_frm_c = open_c(&e, &m_prot_frm, "cross-site", "iframe").await;

    for (rel, host, cookies) in [
        (
            r_pub.as_str(),
            m_pub_frm.host.as_str(),
            [Some(pub_top_c.as_str()), Some(pub_frm_c.as_str()), None],
        ),
        (
            r_prot.as_str(),
            m_prot_frm.host.as_str(),
            [Some(prot_top_c.as_str()), Some(prot_frm_c.as_str()), None],
        ),
    ] {
        let pinned = format!("/_r/{rel}/app.js");
        for cookie in cookies {
            for (site, path, mode, dest) in [
                ("same-site", pinned.as_str(), "no-cors", "script"),
                ("same-site", pinned.as_str(), "cors", "script"),
                ("same-site", "/media/clip.bin", "no-cors", "image"),
                ("same-site", "/", "no-cors", "image"),
                ("cross-site", pinned.as_str(), "no-cors", "script"),
                ("cross-site", "/media/clip.bin", "no-cors", "image"),
                ("cross-site", "/", "no-cors", "image"),
            ] {
                assert_denied(
                    &get(&e, host, path, site, mode, dest, cookie).await,
                    &format!("{site} {rel} {path}"),
                );
            }
            if cookie.is_some() {
                for (path, dest) in [(pinned.as_str(), "script"), ("/", "script")] {
                    assert_denied(
                        &get(&e, host, path, "cross-site", "cors", dest, cookie).await,
                        &format!("cookie cors {rel} {path}"),
                    );
                }
            }
        }
    }

    e.handle.flush().await;
    assert_eq!(egress_bytes(&e, &pub_app).await, None);
    assert_eq!(egress_bytes(&e, &prot_app).await, None);
}

#[tokio::test]
async fn cross_mode_and_cross_host_cookie_isolation() {
    let (prot, pub_app) = (unique("cmprot"), unique("cmpub"));
    let (r_prot, r_pub) = (unique("rcmp"), unique("rcmu"));
    let e = setup(&[(&prot, "protected"), (&pub_app, "public")]).await;
    let files: &[(&str, &[u8])] = &[("index.html", b"<html>iso</html>"), ("app.js", b"iso-js")];

    let m_top = stage_preview(&e, &prot, &r_prot, files).await;
    let m_frm = create_preview(&e, &prot, &r_prot).await;
    let m_pub = stage_preview(&e, &pub_app, &r_pub, files).await;

    let top_c = open_c(&e, &m_top, "none", "document").await;
    let frame_c = open_c(&e, &m_frm, "cross-site", "iframe").await;
    let pub_frame_c = open_c(&e, &m_pub, "cross-site", "iframe").await;

    let p_prot = format!("/_r/{r_prot}/app.js");
    let p_pub = format!("/_r/{r_pub}/app.js");
    for (host, path, site, mode, dest, cookie) in [
        (
            m_top.host.as_str(),
            "/",
            "cross-site",
            "navigate",
            "iframe",
            top_c.as_str(),
        ),
        (
            m_top.host.as_str(),
            p_prot.as_str(),
            "cross-site",
            "no-cors",
            "script",
            top_c.as_str(),
        ),
        (
            m_pub.host.as_str(),
            p_pub.as_str(),
            "cross-site",
            "cors",
            "script",
            pub_frame_c.as_str(),
        ),
        (
            m_frm.host.as_str(),
            "/",
            "same-origin",
            "navigate",
            "document",
            frame_c.as_str(),
        ),
        (
            m_top.host.as_str(),
            "/",
            "cross-site",
            "navigate",
            "iframe",
            frame_c.as_str(),
        ),
        (
            PREVIEW,
            "/",
            "same-origin",
            "navigate",
            "document",
            top_c.as_str(),
        ),
    ] {
        assert_denied(&get(&e, host, path, site, mode, dest, Some(cookie)).await, path);
    }

    let mut h_prot = HeaderMap::new();
    h_prot.insert("cookie", HeaderValue::from_str(&frame_c).expect("cookie"));
    assert_denied(
        &send_hdrs(&e, "GET", &m_frm.host, &p_prot, h_prot).await,
        "absent protected pinned",
    );
    let mut h_doc = HeaderMap::new();
    h_doc.insert("cookie", HeaderValue::from_str(&frame_c).expect("cookie"));
    assert_denied(
        &send_hdrs(&e, "GET", &m_frm.host, "/", h_doc).await,
        "absent frame doc",
    );

    let top_val = top_c.split_once('=').expect("top kv").1;
    let frame_val = frame_c.split_once('=').expect("frame kv").1;
    let fake_frame = format!("__Host-mw_preview_frame={top_val}");
    let fake_top = format!("__Host-mw_preview={frame_val}");

    assert_denied(
        &get(
            &e,
            &m_top.host,
            "/",
            "cross-site",
            "navigate",
            "iframe",
            Some(&fake_frame),
        )
        .await,
        "swap frame",
    );
    assert_denied(
        &get(
            &e,
            &m_frm.host,
            "/",
            "same-origin",
            "navigate",
            "document",
            Some(&fake_top),
        )
        .await,
        "swap top",
    );
}

#[tokio::test]
async fn simultaneous_console_iframe_and_new_tab_preview_stay_release_isolated() {
    let (app, rel_a, rel_b) = (unique("sim"), unique("ra"), unique("rb"));
    let e = setup(&[(&app, "protected")]).await;
    let m_a = stage_preview(
        &e,
        &app,
        &rel_a,
        &[
            ("index.html", b"<html>a</html>"),
            ("app.js", b"js-a"),
            ("media/clip.bin", b"media-a"),
        ],
    )
    .await;
    let m_b = stage_preview(
        &e,
        &app,
        &rel_b,
        &[
            ("index.html", b"<html>b</html>"),
            ("app.js", b"js-b"),
            ("media/clip.bin", b"media-b"),
        ],
    )
    .await;

    let c_a = open_c(&e, &m_a, "none", "document").await;
    let c_b = open_c(&e, &m_b, "cross-site", "iframe").await;

    for (host, rel, good_c, other_rel, bad_c, nav_site, nav_dest, html, media, js, corp) in [
        (
            m_a.host.as_str(),
            rel_a.as_str(),
            c_a.as_str(),
            rel_b.as_str(),
            c_b.as_str(),
            "same-origin",
            "document",
            b"<html>a</html>".as_ref(),
            b"media-a".as_ref(),
            b"js-a".as_ref(),
            "same-origin",
        ),
        (
            m_b.host.as_str(),
            rel_b.as_str(),
            c_b.as_str(),
            rel_a.as_str(),
            c_a.as_str(),
            "cross-site",
            "iframe",
            b"<html>b</html>".as_ref(),
            b"media-b".as_ref(),
            b"js-b".as_ref(),
            "cross-origin",
        ),
    ] {
        assert_ok(
            &get(&e, host, "/", nav_site, "navigate", nav_dest, Some(good_c)).await,
            html,
            corp,
        );
        assert_ok(
            &get(
                &e,
                host,
                "/media/clip.bin",
                "same-origin",
                "no-cors",
                "image",
                Some(good_c),
            )
            .await,
            media,
            "same-origin",
        );
        assert_ok(
            &get(
                &e,
                host,
                &format!("/_r/{rel}/app.js"),
                "same-origin",
                "cors",
                "script",
                Some(good_c),
            )
            .await,
            js,
            "same-origin",
        );
        assert_denied(
            &get(
                &e,
                host,
                &format!("/_r/{other_rel}/app.js"),
                "same-origin",
                "cors",
                "script",
                Some(good_c),
            )
            .await,
            "cross-release blocked",
        );
        assert_denied(
            &get(
                &e,
                host,
                "/media/clip.bin",
                "same-origin",
                "no-cors",
                "image",
                Some(bad_c),
            )
            .await,
            "cross-host cookie blocked",
        );
    }

    let dual = format!("{c_a}; {c_b}");
    let dup = format!("{c_b}; {c_b}");
    for (label, cookie) in [("dual", dual.as_str()), ("duplicate", dup.as_str())] {
        assert_denied(
            &get(
                &e,
                &m_b.host,
                "/media/clip.bin",
                "same-origin",
                "no-cors",
                "image",
                Some(cookie),
            )
            .await,
            label,
        );
        assert_denied(
            &get(
                &e,
                &m_b.host,
                &format!("/_r/{rel_b}/app.js"),
                "same-origin",
                "cors",
                "script",
                Some(cookie),
            )
            .await,
            label,
        );
    }
}

#[tokio::test]
async fn non_navigation_and_wrong_host_token_probes_preserve_token_for_operator() {
    let (app, rel) = (unique("probe"), unique("rp"));
    let e = setup(&[(&app, "public")]).await;
    let p = stage_preview(&e, &app, &rel, &[("index.html", b"<html>ok</html>")]).await;
    let other = create_preview(&e, &app, &rel).await;

    let absent = send_hdrs(&e, "GET", &p.host, &p.path, HeaderMap::new()).await;
    assert_denied(&absent, "absent-probe");
    assert!(absent.headers.get("set-cookie").is_none());
    assert!(!token_used(&e, &p).await);

    assert_denied(
        &get(&e, &p.host, &p.path, "cross-site", "no-cors", "image", None).await,
        "probe",
    );
    assert!(!token_used(&e, &p).await);

    for bad_host in [PREVIEW, other.host.as_str()] {
        assert_denied(
            &get(&e, bad_host, &p.path, "cross-site", "navigate", "iframe", None).await,
            bad_host,
        );
        assert!(!token_used(&e, &p).await);
    }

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
    let active_m = stage_preview(&e, &app, &rel, files).await;
    let unused_m = create_preview(&e, &app, &rel).await;
    let frame_c = open_c(&e, &active_m, "cross-site", "iframe").await;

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
        for (host, path) in [
            (unused_m.host.as_str(), unused_m.path.as_str()),
            (active_m.host.as_str(), "/"),
            (active_m.host.as_str(), pinned_js.as_str()),
        ] {
            let mut h = base.clone();
            if path == "/" {
                h.insert("cookie", HeaderValue::from_str(&frame_c).expect("cookie"));
            }
            assert_denied(
                &send_hdrs(&e, "GET", host, path, h).await,
                &format!("{label} {path}"),
            );
        }
    }

    assert!(!token_used(&e, &unused_m).await);
    e.handle.flush().await;
    assert_eq!(egress_bytes(&e, &app).await, None);
}

#[tokio::test]
async fn cookieless_cors_module_import_bound_to_preview_host() {
    let (pub_app, prot_app) = (unique("corspub"), unique("corsprot"));
    let (r_pub, r_prot) = (unique("rcorsp"), unique("rcorsx"));
    let e = setup(&[(&pub_app, "public"), (&prot_app, "protected")]).await;
    let pub_js = b"export const v = 1;";
    let prot_js = b"export const v = 2;";
    let pub_m = stage_preview(
        &e,
        &pub_app,
        &r_pub,
        &[("index.html", b"<html>pub</html>"), ("app.js", pub_js)],
    )
    .await;
    let prot_m = stage_preview(
        &e,
        &prot_app,
        &r_prot,
        &[("index.html", b"<html>prot</html>"), ("app.js", prot_js)],
    )
    .await;

    open(&e, &pub_m, "cross-site", "iframe").await;
    open(&e, &prot_m, "cross-site", "iframe").await;

    let ok = get(
        &e,
        &pub_m.host,
        &format!("/_r/{r_pub}/app.js"),
        "cross-site",
        "cors",
        "script",
        None,
    )
    .await;
    assert_ok(&ok, pub_js, "cross-origin");
    assert_eq!(ok.header("access-control-allow-origin"), "*");

    for host in [PREVIEW, prot_m.host.as_str()] {
        assert_denied(
            &get(
                &e,
                host,
                &format!("/_r/{r_pub}/app.js"),
                "cross-site",
                "cors",
                "script",
                None,
            )
            .await,
            host,
        );
    }

    assert_denied(
        &get(
            &e,
            &prot_m.host,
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
