//! AC01 release boundaries against a real PostgreSQL (MW_TEST_DATABASE_URL).

#![allow(clippy::unwrap_used)]

mod support;

use axum::http::StatusCode;
use support::{CONSOLE, PREVIEW, Raw, app_host, env, manifest_json, raw_tar, release, unique};

fn media() -> Vec<u8> {
    (0..1000u32).map(|i| (i % 251) as u8).collect()
}

fn site(app: &str, rel: &str) -> Vec<u8> {
    let index = format!("<html>{rel}</html>");
    let js = format!("{rel}-js");
    release(
        app,
        rel,
        &[
            ("index.html", index.as_bytes()),
            ("app.js", js.as_bytes()),
            ("media/clip.bin", &media()),
        ],
    )
}

#[tokio::test]
async fn ac01_independent_activation_pinning_rollback_and_platform_paths() {
    let (a, b) = (unique("a"), unique("b"));
    let e = env(&[(&a, "public"), (&b, "public")]).await;
    let (ha, hb) = (app_host(&a), app_host(&b));
    for (app, rel) in [(&a, "r1"), (&a, "r2"), (&b, "b1")] {
        let r = e.upload(app, site(app, rel)).await;
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    }
    // Placed files are read-only, nested ones included.
    let clip = e.kernel.config.artifacts_dir.join(&a).join("r1/media/clip.bin");
    assert!(std::fs::metadata(clip).unwrap().permissions().readonly());
    assert_eq!(e.activate(&a, "r1", 0).await.status, StatusCode::OK);
    assert_eq!(e.activate(&b, "b1", 0).await.status, StatusCode::OK);
    assert_eq!(e.get(&ha, "/").await.body, "<html>r1</html>");
    assert_eq!(e.get(&ha, "/").await.header("x-mw-release"), format!("{a}@r1"));
    assert_eq!(e.get(&hb, "/deep/link").await.body, "<html>b1</html>");

    // Activating a new release leaves the old page's pinned assets intact.
    assert_eq!(e.activate(&a, "r2", 1).await.status, StatusCode::OK);
    assert_eq!(e.get(&ha, "/").await.body, "<html>r2</html>");
    let old = e.get(&ha, "/_r/r1/app.js").await;
    assert_eq!(
        (old.status, old.body.as_ref()),
        (StatusCode::OK, b"r1-js".as_ref())
    );
    assert_eq!(old.header("cache-control"), "public, max-age=31536000, immutable");
    // Only protected files are pinned to their own origin.
    assert_eq!(old.header("cross-origin-resource-policy"), "");
    assert_eq!(
        e.get(&hb, "/").await.body,
        "<html>b1</html>",
        "other app unaffected"
    );

    // A stale expected_version is a conflict and changes nothing.
    assert_eq!(e.activate(&a, "r1", 1).await.status, StatusCode::CONFLICT);
    assert_eq!(e.active_release(&a).await.as_deref(), Some("r2"));

    // Rollback, then the newer release's pinned assets still serve.
    assert_eq!(e.activate(&a, "r1", 2).await.status, StatusCode::OK);
    assert_eq!(e.get(&ha, "/").await.body, "<html>r1</html>");
    assert_eq!(e.get(&ha, "/_r/r2/app.js").await.body, "r2-js");

    // A release pinned under another app's origin is never served there.
    assert_eq!(e.get(&hb, "/_r/r1/app.js").await.status, StatusCode::NOT_FOUND);

    // Retired releases stop serving pinned bytes; the active one cannot be retired.
    assert_eq!(e.retire(&a, "r1").await.status, StatusCode::CONFLICT);
    assert_eq!(e.retire(&a, "r2").await.status, StatusCode::OK);
    assert_eq!(e.get(&ha, "/_r/r2/app.js").await.status, StatusCode::NOT_FOUND);
    // A retired release cannot be activated: the app would serve nothing.
    let retired = e.activate(&a, "r2", 3).await;
    assert_eq!(retired.json()["error"]["code"], "validation_failed");
    assert_eq!(e.active_release(&a).await.as_deref(), Some("r1"));

    // Platform paths answer JSON 404, never the SPA.
    let mw = e.get(&ha, "/_mw/api/unknown").await;
    assert_eq!(mw.status, StatusCode::NOT_FOUND);
    assert_eq!(mw.json()["error"]["code"], "not_found");

    // A doubled leading slash never becomes a protocol-relative redirect.
    let open = e.get(&ha, "//evil.com/").await;
    assert_eq!(open.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(open.header("location"), "/evil.com");

    // Media byte ranges.
    let range = e
        .send("GET", &ha, "/media/clip.bin", &[("range", "bytes=10-19")], vec![])
        .await;
    assert_eq!(range.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(range.header("content-range"), "bytes 10-19/1000");
    assert_eq!(range.body.as_ref(), &media()[10..20]);
}

#[tokio::test]
async fn ac01_malicious_archives_are_rejected_and_active_release_is_unchanged() {
    let app = unique("m");
    let e = env(&[(&app, "public")]).await;
    assert_eq!(
        e.upload(&app, site(&app, "good")).await.status,
        StatusCode::CREATED
    );
    assert_eq!(e.activate(&app, "good", 0).await.status, StatusCode::OK);

    let index: &[u8] = b"<html>bad</html>";
    let m = manifest_json(&app, "bad", index, None);
    let wrong = manifest_json(&app, "bad", index, Some(&"0".repeat(64)));
    let bomb = vec![0u8; 200 * 1024];
    let long_name = vec![b'a'; 1 << 20];
    let bomb_manifest = serde_json::json!({
        "schema": 1, "app": app, "release": "bad", "base": "/_r/bad/", "entry": "index.html",
        "files": {"index.html": {"sha256": support::sha(&bomb), "size": bomb.len()}},
    })
    .to_string();
    let array_manifest = format!("[{}0]", "0,".repeat(48 * 1024));
    // Lists stop deserializing at their cap, before they are built in full.
    let long_list = serde_json::json!({
        "schema": 1, "app": app, "release": "bad", "base": "/_r/bad/", "entry": "index.html",
        "files": {"index.html": {"sha256": support::sha(index), "size": index.len()}},
        "cross_origin_resource": vec!["index.html"; 257],
    })
    .to_string();
    // Each case names the reason it must be refused for: a weaker check can still refuse the
    // archive later (an extra file), which a count alone would not notice.
    let cases: Vec<(&str, &str, Vec<u8>)> = vec![
        (
            "traversal",
            "parent-directory path",
            raw_tar(
                &[
                    Raw::File(b"manifest.json", &m),
                    Raw::File(b"index.html", index),
                    Raw::File(b"../evil", b"x"),
                ],
                false,
            ),
        ),
        (
            "symlink",
            "is not a regular file",
            raw_tar(
                &[
                    Raw::File(b"manifest.json", &m),
                    Raw::File(b"index.html", index),
                    Raw::Symlink(b"link", "/etc/passwd"),
                ],
                false,
            ),
        ),
        (
            "duplicate",
            "more than once",
            raw_tar(
                &[
                    Raw::File(b"manifest.json", &m),
                    Raw::File(b"index.html", index),
                    Raw::File(b"./index.html", index),
                ],
                false,
            ),
        ),
        (
            "digest",
            "sha256 of",
            raw_tar(
                &[
                    Raw::File(b"manifest.json", &wrong),
                    Raw::File(b"index.html", index),
                ],
                true,
            ),
        ),
        (
            "extra",
            "is not listed in the manifest",
            raw_tar(
                &[
                    Raw::File(b"manifest.json", &m),
                    Raw::File(b"index.html", index),
                    Raw::File(b"extra.txt", b"x"),
                ],
                false,
            ),
        ),
        (
            "size bomb",
            "more bytes than the limit",
            raw_tar(
                &[
                    Raw::File(b"manifest.json", bomb_manifest.as_bytes()),
                    Raw::File(b"index.html", &bomb),
                ],
                true,
            ),
        ),
        // A rejected archive's manifest is parsed again only to name the release; a large
        // numeric array once expanded to hundreds of MB there (see archive::named_release).
        (
            "array manifest",
            "manifest.json is invalid",
            raw_tar(
                &[
                    Raw::File(b"manifest.json", array_manifest.as_bytes()),
                    Raw::File(b"index.html", index),
                ],
                true,
            ),
        ),
        (
            "long list",
            "cross_origin_resource has more than 256 entries",
            raw_tar(
                &[
                    Raw::File(b"manifest.json", long_list.as_bytes()),
                    Raw::File(b"index.html", index),
                ],
                false,
            ),
        ),
        // tar reads long-name records whole before any entry check; the reader budget stops it.
        (
            "long name header",
            "headers or data exceed the size limit",
            raw_tar(
                &[
                    Raw::File(b"manifest.json", &m),
                    Raw::LongName(&long_name),
                    Raw::File(b"x", index),
                ],
                true,
            ),
        ),
        (
            "case collision",
            "differs from another only by case",
            raw_tar(
                &[
                    Raw::File(b"manifest.json", &m),
                    Raw::File(b"index.html", index),
                    Raw::File(b"Index.html", index),
                ],
                false,
            ),
        ),
    ];
    for (name, _, archive) in &cases {
        let r = e.upload(&app, archive.clone()).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {:?}", r.body);
        assert_eq!(r.json()["error"]["code"], "validation_failed", "{name}");
        if *name == "traversal" {
            // The extra file would also fail the manifest check; the path guard must answer first.
            assert_eq!(
                r.json()["error"]["message"],
                "archive contains a parent-directory path"
            );
        }
        assert_eq!(
            e.get(&app_host(&app), "/").await.body,
            "<html>good</html>",
            "{name}"
        );
    }
    let reasons: Vec<String> = sqlx::query_scalar(
        "SELECT reason FROM releases WHERE app_id = $1 AND state = 'rejected' ORDER BY upload_id",
    )
    .bind(&app)
    .fetch_all(&e.kernel.db)
    .await
    .unwrap();
    assert_eq!(reasons.len(), cases.len());
    for ((name, want, _), got) in cases.iter().zip(&reasons) {
        assert!(got.contains(want), "{name}: {got}");
    }
    // The wrong-digest case still names its release from a manifest with fields the display
    // parse does not know about; the array manifest names none.
    let named: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT release_id FROM releases WHERE app_id = $1 AND state = 'rejected' ORDER BY upload_id",
    )
    .bind(&app)
    .fetch_all(&e.kernel.db)
    .await
    .unwrap();
    assert_eq!(named[3].as_deref(), Some("bad"), "wrong digest: {named:?}");
    assert_eq!(named[6], None, "array manifest: {named:?}");
    assert_eq!(e.active_release(&app).await.as_deref(), Some("good"));
    assert!(!e.kernel.config.artifacts_dir.join(&app).join("bad").exists());
}

#[tokio::test]
async fn protected_app_files_need_a_session() {
    let app = unique("p");
    let e = env(&[(&app, "protected")]).await;
    assert_eq!(e.upload(&app, site(&app, "v1")).await.status, StatusCode::CREATED);
    assert_eq!(e.activate(&app, "v1", 0).await.status, StatusCode::OK);
    let host = app_host(&app);
    let asset = e.get(&host, "/_r/v1/app.js").await;
    assert_eq!(asset.status, StatusCode::UNAUTHORIZED);
    assert!(asset.body.len() < 300 && !asset.body.starts_with(b"v1-js"));
    let doc = e
        .send("GET", &host, "/work?x=1", &[("accept", "text/html")], vec![])
        .await;
    assert_eq!(doc.status, StatusCode::SEE_OTHER);
    assert_eq!(
        doc.header("location"),
        "/_mw/auth/login?return_to=%2Fwork%3Fx%3D1"
    );

    // A user with access gets the pinned file, which no shared cache may keep.
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(e.operator)
        .bind(&app)
        .execute(&e.kernel.db)
        .await
        .unwrap();
    let session = format!("app:{}:{app}", e.operator);
    let asset = e
        .send(
            "GET",
            &host,
            "/_r/v1/app.js",
            &[("x-test-session", &session)],
            vec![],
        )
        .await;
    assert_eq!(
        (asset.status, asset.body.as_ref()),
        (StatusCode::OK, b"v1-js".as_ref())
    );
    assert_eq!(
        asset.header("cache-control"),
        "private, max-age=31536000, immutable"
    );
}

#[tokio::test]
async fn preview_origin_without_token_is_forbidden_and_has_no_api() {
    let e = env(&[]).await;
    for path in [
        "/",
        "/_preview/not-a-token",
        "/_mw/api/v1/app",
        "/api/v1/me",
        "/_r/x/app.js",
    ] {
        let r = e.get(PREVIEW, path).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
        assert!(
            r.header("content-security-policy").contains("connect-src 'none'"),
            "{path}"
        );
    }
    let post = e
        .send("POST", PREVIEW, "/api/v1/admin/previews", &[], b"{}".to_vec())
        .await;
    assert_ne!(post.status, StatusCode::CREATED);
}

/// Activation authorizes before it reads the body: a body that is not even JSON gets 403, not
/// a parse error, for a signed-in principal who may not publish the app.
#[tokio::test]
async fn activate_refuses_a_non_publisher_before_reading_the_body() {
    let app = unique("act");
    let e = env(&[(&app, "public")]).await;
    let stranger = format!("management:{}:", uuid::Uuid::new_v4());
    let path = format!("/api/v1/admin/apps/{app}/activate");
    let headers = [
        ("x-test-session", stranger.as_str()),
        ("content-type", "application/json"),
    ];
    let r = e.send("POST", CONSOLE, &path, &headers, b"{".to_vec()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

/// The CLI path (`release-stage`, `release-activate`) shares the route's staging and
/// compare-and-set, and is audited with no principal and `source: cli`.
#[tokio::test]
async fn cli_stage_and_activate_are_audited_without_a_principal() {
    let app = unique("c");
    let e = env(&[(&app, "public")]).await;
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.tar.gz");
    std::fs::write(&good, site(&app, "c1")).unwrap();
    let staged = releases::stage_file(&e.kernel, &app, &good).await.unwrap();
    assert_eq!(
        (staged["release"].as_str(), staged["state"].as_str()),
        (Some("c1"), Some("validated"))
    );
    assert!(good.exists(), "the operator's file is never removed");
    let reused = releases::stage_file(&e.kernel, &app, &good).await.unwrap_err();
    assert_eq!(reused.code.as_str(), "conflict");
    assert!(
        releases::activate(&e.kernel, &app, "c1", 7).await.is_err(),
        "stale version"
    );
    assert_eq!(releases::activate(&e.kernel, &app, "c1", 0).await.unwrap(), 1);
    assert_eq!(
        e.get(&app_host(&app), "/").await.header("x-mw-release"),
        format!("{app}@c1")
    );

    let rows: Vec<(String, String, Option<uuid::Uuid>, Option<String>)> = sqlx::query_as(
        "SELECT action, outcome, actor_principal, detail->>'source' FROM audit_events
          WHERE target_id = $1 ORDER BY id",
    )
    .bind(&app)
    .fetch_all(&e.kernel.db)
    .await
    .unwrap();
    let cli: Vec<(&str, &str)> = rows
        .iter()
        .filter(|r| r.2.is_none() && r.3.as_deref() == Some("cli"))
        .map(|r| (r.0.as_str(), r.1.as_str()))
        .collect();
    assert_eq!(
        cli,
        [
            ("release.upload", "success"),
            ("release.upload", "refused"),
            ("release.activate", "refused"),
            ("release.activate", "success"),
        ]
    );
    let uploaders: Vec<Option<uuid::Uuid>> =
        sqlx::query_scalar("SELECT uploaded_by FROM releases WHERE app_id = $1")
            .bind(&app)
            .fetch_all(&e.kernel.db)
            .await
            .unwrap();
    assert!(
        uploaders.len() == 2 && uploaders.iter().all(Option::is_none),
        "{uploaders:?}"
    );
}

#[tokio::test]
async fn uploads_run_one_at_a_time() {
    let app = unique("u");
    let e = env(&[(&app, "public")]).await;
    // Another upload (here, the CLI's) holds the staging lock.
    let held = std::fs::File::open(&e.kernel.config.staging_dir).unwrap();
    rustix::fs::flock(&held, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    let busy = e.upload(&app, site(&app, "v1")).await;
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE, "{:?}", busy.body);
    assert_eq!(busy.json()["error"]["code"], "overloaded");
    drop(held);
    assert_eq!(e.upload(&app, site(&app, "v1")).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_body_still_arriving_does_not_hold_the_staging_lock() {
    let app = unique("s");
    let e = env(&[(&app, "public")]).await;
    let archive = site(&app, "v1");
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(1);
    let stream = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) });
    let upload = e.upload_body(&app, axum::body::Body::from_stream(stream));
    let probe = async {
        let staging = e.kernel.config.staging_dir.clone();
        tx.send(Ok(archive[..100].to_vec().into())).await.unwrap();
        // Wait until the server has written the first chunk to its archive file.
        let mut started = false;
        for _ in 0..500 {
            started = std::fs::read_dir(&staging).unwrap().flatten().any(|f| {
                f.file_name().to_string_lossy().ends_with(".archive")
                    && f.metadata().is_ok_and(|m| m.len() > 0)
            });
            if started {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(started, "the upload never started receiving");
        let probe = std::fs::File::open(&staging).unwrap();
        rustix::fs::flock(&probe, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .expect("another stage can take the lock while this body arrives");
        drop(probe);
        tx.send(Ok(archive[100..].to_vec().into())).await.unwrap();
        drop(tx);
    };
    let (reply, ()) = tokio::join!(upload, probe);
    assert_eq!(reply.status, StatusCode::CREATED, "{:?}", reply.body);
}
