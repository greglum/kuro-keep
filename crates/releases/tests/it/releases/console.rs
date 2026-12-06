//! Console files at the root mount and at a subpath mount.

use axum::http::StatusCode;

use crate::support::{CONSOLE, Env, env};

/// An installed console build mounted at `base`.
async fn console_at(base: &str) -> Env {
    let mut e = env(&[]).await;
    let dir = e.kernel.config.console_dir.clone();
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(dir.join("index.html"), "<html>console</html>").unwrap();
    std::fs::write(dir.join("assets/app.js"), "console-js").unwrap();
    e.mount_console(base).await;
    e
}

#[tokio::test]
async fn slashless_console_mount_redirects_to_its_trailing_slash() {
    let e = console_at("/platform/").await;
    for (path, location) in [
        ("/platform", "/platform/"),
        ("/platform?", "/platform/"),
        ("/platform?x=1", "/platform/?x=1"),
        // The query stays a query, and a doubled slash never becomes `//host`.
        (
            "/platform?next=//evil.com/&y=%2F",
            "/platform/?next=//evil.com/&y=%2F",
        ),
        // A raw UTF-8 query cannot drop the Location header.
        ("/platform?q=\u{e9}", "/platform/?q=%C3%A9"),
    ] {
        for method in ["GET", "HEAD"] {
            let r = e.send(method, CONSOLE, path, &[], vec![]).await;
            assert_eq!(r.status, StatusCode::MOVED_PERMANENTLY, "{method} {path}");
            assert_eq!(r.header("location"), location, "{method} {path}");
            assert_eq!(r.header("cache-control"), "no-cache", "{method} {path}");
            assert!(r.body.is_empty(), "{method} {path}");
        }
    }
    let post = e.send("POST", CONSOLE, "/platform", &[], vec![]).await;
    assert_eq!(post.status, StatusCode::NOT_FOUND);

    for path in ["/platform/", "/platform/?x=1", "/platform/operations/audit"] {
        let r = e.get(CONSOLE, path).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert_eq!(r.body, "<html>console</html>", "{path}");
    }
    assert_eq!(e.get(CONSOLE, "/platform/assets/app.js").await.body, "console-js");
    let config = e.get(CONSOLE, "/platform/config.json").await;
    assert_eq!(config.json()["basePath"], "/platform/");
    for outside in ["/", "/platformer", "/assets/app.js"] {
        assert_eq!(
            e.get(CONSOLE, outside).await.status,
            StatusCode::NOT_FOUND,
            "{outside}"
        );
    }
}

#[tokio::test]
async fn root_console_mount_never_redirects() {
    let mut e = console_at("/").await;
    for path in ["/", "/?x=1", "//", "/platform", "/platform/"] {
        let r = e.get(CONSOLE, path).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert_eq!(r.body, "<html>console</html>", "{path}");
        assert_eq!(r.header("location"), "", "{path}");
    }
    assert_eq!(e.get(CONSOLE, "/assets/app.js").await.body, "console-js");
    // Config accepts these bases; they must not become a `//` redirect, a loop or a wrong path.
    for (base, path) in [
        ("//", "/"),
        ("//x/", "//x"),
        ("/a//", "/a/"),
        ("/tools#v2/", "/tools%23v2"),
        ("/api/tools/", "/%61pi/tools"),
    ] {
        e.mount_console(base).await;
        assert_eq!(e.get(CONSOLE, path).await.header("location"), "", "{base}");
    }
}
