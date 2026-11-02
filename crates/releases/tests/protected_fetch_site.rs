//! A protected app's files refuse subresource requests from another origin on the same site or
//! another site (`Sec-Fetch-Site`), even with the viewer's session; navigations and the app's
//! own pages still load (MW_TEST_DATABASE_URL).

#![allow(clippy::unwrap_used)]

mod support;

use axum::http::StatusCode;
use support::{app_host, env, release, unique};

#[tokio::test]
async fn protected_files_refuse_other_site_subresource_requests() {
    let app = unique("p");
    let e = env(&[(&app, "protected")]).await;
    let archive = release(
        &app,
        "v1",
        &[("index.html", b"<html>v1</html>"), ("app.js", b"v1-js")],
    );
    assert_eq!(e.upload(&app, archive).await.status, StatusCode::CREATED);
    assert_eq!(e.activate(&app, "v1", 0).await.status, StatusCode::OK);
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(e.operator)
        .bind(&app)
        .execute(&e.kernel.db)
        .await
        .unwrap();
    let session = format!("app:{}:{app}", e.operator);
    let host = app_host(&app);
    for (site, mode, path, status) in [
        (
            Some("same-site"),
            "no-cors",
            "/_r/v1/app.js",
            StatusCode::FORBIDDEN,
        ),
        (
            Some("cross-site"),
            "no-cors",
            "/_r/v1/app.js",
            StatusCode::FORBIDDEN,
        ),
        (Some("same-origin"), "no-cors", "/_r/v1/app.js", StatusCode::OK),
        (Some("none"), "navigate", "/", StatusCode::OK),
        (Some("same-site"), "navigate", "/", StatusCode::OK),
        (None, "", "/_r/v1/app.js", StatusCode::OK),
    ] {
        let mut headers = vec![("x-test-session", session.as_str())];
        if let Some(site) = site {
            headers.extend([("sec-fetch-site", site), ("sec-fetch-mode", mode)]);
        }
        let r = e.send("GET", &host, path, &headers, vec![]).await;
        assert_eq!(r.status, status, "{site:?} {mode} {path}");
        let served = r.body.starts_with(b"v1") || r.body.starts_with(b"<html>v1");
        assert_eq!(served, status == StatusCode::OK, "{site:?} {path}");
        // A cached copy never reaches the server's check, so the browser must refuse it too.
        if served {
            assert_eq!(r.header("cross-origin-resource-policy"), "same-origin", "{path}");
        }
    }
}
