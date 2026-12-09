use std::net::IpAddr;

use axum::http::Method;

use crate::support::env;

async fn flow_count(db: &sqlx::PgPool, host: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM login_flows WHERE host = $1")
        .bind(host)
        .fetch_one(db)
        .await
        .expect("count login_flows")
}

#[tokio::test]
async fn subresource_and_cookieless_requests_cannot_exhaust_login_limiters() {
    let e = env().await;
    let nav = [("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "document")];

    // 1. Subresource / non-document login requests are refused with 403 and neither write
    //    login_flows rows nor consume the per-IP start budget.
    let peer_a = IpAddr::from([192, 0, 2, 51]);
    for _ in 0..15 {
        let r = e
            .send_from(
                peer_a,
                Method::GET,
                &e.mgmt,
                "/auth/login",
                &[("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "image")],
                None,
            )
            .await;
        assert_eq!((r.status, r.code()), (403, "forbidden"));
    }
    for (host, path, hdrs) in [
        (
            &e.mgmt,
            "/auth/login",
            [("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "iframe")],
        ),
        (
            &e.mgmt,
            "/auth/login",
            [("sec-fetch-mode", "cors"), ("sec-fetch-dest", "empty")],
        ),
        (
            &e.app_host,
            "/_mw/auth/login",
            [("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "image")],
        ),
    ] {
        let r = e.send_from(peer_a, Method::GET, host, path, &hdrs, None).await;
        assert_eq!((r.status, r.code()), (403, "forbidden"));
    }
    assert_eq!(flow_count(&e.kernel.db, &e.mgmt).await, 0);
    assert_eq!(flow_count(&e.kernel.db, &e.app_host).await, 0);

    let r = e
        .send_from(peer_a, Method::GET, &e.mgmt, "/auth/login", &nav, None)
        .await;
    assert_eq!(r.status, 302);
    assert_eq!(flow_count(&e.kernel.db, &e.mgmt).await, 1);

    // 2. Callback subresources return 403 without Set-Cookie; cookieless or codeless callbacks
    //    return 401 without debiting the shared limiter so real login still succeeds.
    let peer_b = IpAddr::from([192, 0, 2, 52]);
    for _ in 0..15 {
        let r = e
            .send_from(
                peer_b,
                Method::GET,
                &e.mgmt,
                "/auth/callback?code=c&state=s",
                &[("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "image")],
                None,
            )
            .await;
        assert_eq!((r.status, r.code()), (403, "forbidden"));
        assert!(r.cookies.is_empty(), "403 callback must not clear binding cookie");
    }
    for _ in 0..15 {
        let r = e
            .send_from(
                peer_b,
                Method::GET,
                &e.mgmt,
                "/auth/callback?code=c&state=s",
                &nav,
                None,
            )
            .await;
        assert_eq!((r.status, r.code()), (401, "unauthenticated"));
    }
    for _ in 0..15 {
        let r = e
            .send_from(peer_b, Method::GET, &e.mgmt, "/auth/callback", &nav, None)
            .await;
        assert_eq!((r.status, r.code()), (401, "unauthenticated"));
    }
    let r = e
        .send_from(peer_b, Method::GET, &e.mgmt, "/auth/login", &nav, None)
        .await;
    assert_eq!(r.status, 302);

    // 3. Callbacks carrying a binding cookie remain rate-limited before touching the database.
    let peer_c = IpAddr::from([192, 0, 2, 53]);
    let start = e
        .send_from(peer_c, Method::GET, &e.mgmt, "/auth/login", &nav, None)
        .await;
    assert_eq!(start.status, 302);
    let binding = start.cookie("mw_login").expect("binding cookie");
    let cookie_nav = [
        ("cookie", binding.as_str()),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-dest", "document"),
    ];
    let mut statuses = Vec::new();
    for _ in 0..15 {
        let r = e
            .send_from(
                peer_c,
                Method::GET,
                &e.mgmt,
                "/auth/callback?code=c&state=wrong",
                &cookie_nav,
                None,
            )
            .await;
        statuses.push((r.status, r.code().to_owned()));
    }
    assert!(
        statuses
            .iter()
            .any(|(st, code)| *st == 503 && code == "overloaded"),
        "expected cookie-bound callback burst to hit 503 overloaded: {statuses:?}"
    );
}
