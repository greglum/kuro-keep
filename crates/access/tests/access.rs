//! Contract tests for identity, sessions, CSRF and grants against real PostgreSQL and the
//! fixture issuer. Database URL: `MW_TEST_DATABASE_URL` (default in `support::DEFAULT_DB`).

mod support;

use axum::http::Method;
use kernel::authz::{Operation, authorize};
use serde_json::json;
use support::{env, with_param};

#[tokio::test]
async fn oidc_login_creates_a_session_and_tampered_flows_fail() {
    let e = env().await;

    // A genuine login: signature, issuer, audience and nonce all validate.
    let (url, binding) = e.start(&e.mgmt).await;
    let callback = e.authorize(&url, "operator-1").await;
    let done = e.finish(&e.mgmt, &callback, Some(&binding)).await;
    assert_eq!((done.status, done.location.as_deref()), (302, Some("/home")));
    let cookie = done.cookie("mw_session").expect("session cookie");
    let me = e.get(&e.mgmt, "/api/v1/me", &cookie).await;
    assert_eq!(me.status, 200);
    assert_eq!(me.body["principal"]["subject"], "operator-1");
    assert_eq!(me.body["is_operator"], true, "bootstrap operator");

    // The same callback cannot be replayed: the flow is single use.
    assert_eq!(e.finish(&e.mgmt, &callback, Some(&binding)).await.status, 401);

    // A changed state, or a callback without this browser's binding cookie, fails.
    let (url, binding) = e.start(&e.mgmt).await;
    let callback = e.authorize(&url, "user-1").await;
    let forged = with_param(&callback, "state", "forged-state-value");
    assert_eq!(e.finish(&e.mgmt, &forged, Some(&binding)).await.status, 401);
    let (url, _other_binding) = e.start(&e.mgmt).await;
    let callback = e.authorize(&url, "user-1").await;
    assert_eq!(e.finish(&e.mgmt, &callback, None).await.status, 401);
    assert_eq!(
        e.finish(&e.mgmt, &callback, Some(&binding)).await.status,
        401,
        "another flow's binding"
    );

    // PKCE: flow B's code redeemed with flow A's state (and so A's verifier) is refused.
    let (url_a, binding_a) = e.start(&e.mgmt).await;
    let (url_b, _) = e.start(&e.mgmt).await;
    let callback_a = e.authorize(&url_a, "user-1").await;
    let callback_b = e.authorize(&url_b, "user-1").await;
    let code_b = url::Url::parse(&format!("http://x{callback_b}"))
        .expect("url")
        .query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .expect("code");
    let swapped = with_param(&callback_a, "code", &code_b);
    assert_eq!(e.finish(&e.mgmt, &swapped, Some(&binding_a)).await.status, 401);

    // Nonce: an ID token minted for a different nonce is refused even with valid PKCE.
    let (url, binding) = e.start(&e.mgmt).await;
    let callback = e
        .authorize(&with_param(&url, "nonce", "attacker-nonce"), "user-1")
        .await;
    assert_eq!(e.finish(&e.mgmt, &callback, Some(&binding)).await.status, 401);

    // return_to must stay on this origin.
    for bad in ["//evil.test/x", "https://evil.test/", "/\\evil.test", "evil"] {
        let path = format!(
            "/auth/login?return_to={}",
            url::form_urlencoded::byte_serialize(bad.as_bytes()).collect::<String>()
        );
        let r = e.send(Method::GET, &e.mgmt, &path, &[], None).await;
        assert_eq!((r.status, r.code()), (422, "validation_failed"), "{bad}");
    }
}

#[tokio::test]
async fn sessions_are_bound_to_host_and_kind_and_app_sessions_cannot_administer() {
    let e = env().await;
    sqlx::query("INSERT INTO apps (id, display_name) VALUES ($1, 'Test app')")
        .bind(&e.app_id)
        .execute(&e.kernel.db)
        .await
        .expect("app");
    let app = e.login(&e.app_host, "operator-1").await;
    let mgmt = e.login(&e.mgmt, "operator-1").await;

    // Each cookie is ignored on the other host (401, not 403: no session was attached).
    assert_eq!(e.get(&e.mgmt, "/api/v1/me", &app.cookie).await.status, 401);
    assert_eq!(e.get(&e.app_host, "/api/v1/me", &mgmt.cookie).await.status, 401);

    // AC02: an operator's app session on its own origin still cannot reach administration.
    let r = e.get(&e.app_host, "/api/v1/admin/apps", &app.cookie).await;
    assert_eq!((r.status, r.code()), (403, "forbidden"));
    let r = e
        .mutate(
            Method::POST,
            &e.app_host,
            "/api/v1/admin/apps",
            &app,
            json!({"id": "zz-new", "display_name": "x"}),
        )
        .await;
    assert_eq!((r.status, r.code()), (403, "forbidden"));
    assert_eq!(
        e.get(&e.mgmt, "/api/v1/admin/apps", &mgmt.cookie).await.status,
        200
    );

    // Signing in again on a host revokes the session the browser presented there.
    let (url, binding) = e.start(&e.mgmt).await;
    let callback = e.authorize(&url, "operator-1").await;
    let both = format!("{binding}; {}", mgmt.cookie);
    let again = e.finish(&e.mgmt, &callback, Some(&both)).await;
    assert_eq!(again.status, 302);
    let fresh = again.cookie("mw_session").expect("new session cookie");
    assert_eq!(
        e.get(&e.mgmt, "/api/v1/me", &mgmt.cookie).await.status,
        401,
        "replaced"
    );
    assert_eq!(e.get(&e.mgmt, "/api/v1/me", &fresh).await.status, 200);
}

#[tokio::test]
async fn mutations_need_csrf_token_and_origin_and_logout_revokes() {
    let e = env().await;
    let op = e.login(&e.mgmt, "operator-1").await;
    let body = json!({ "id": e.app_id, "display_name": "CSRF app" });
    let origin = format!("http://{}", e.mgmt);
    let cases: [&[(&str, &str)]; 3] = [
        &[("cookie", &op.cookie), ("origin", &origin)],
        &[
            ("cookie", &op.cookie),
            ("x-csrf-token", &op.csrf),
            ("origin", "http://evil.localhost"),
        ],
        &[
            ("cookie", &op.cookie),
            ("x-csrf-token", "wrong"),
            ("origin", &origin),
        ],
    ];
    for headers in cases {
        let r = e
            .send(
                Method::POST,
                &e.mgmt,
                "/api/v1/admin/apps",
                headers,
                Some(body.clone()),
            )
            .await;
        assert_eq!((r.status, r.code()), (403, "csrf_failed"));
    }
    // Every mutating method needs the token, not only POST.
    let no_token: &[(&str, &str)] = &[("cookie", &op.cookie), ("origin", &origin)];
    let patch_path = format!("/api/v1/admin/apps/{}", e.app_id);
    for (method, path) in [
        (Method::PATCH, patch_path.as_str()),
        (Method::DELETE, "/api/v1/admin/grants"),
        (Method::PUT, "/api/v1/admin/grants"),
    ] {
        let r = e
            .send(method.clone(), &e.mgmt, path, no_token, Some(json!({})))
            .await;
        assert_eq!((r.status, r.code()), (403, "csrf_failed"), "{method}");
    }
    assert_eq!(
        e.mutate(Method::POST, &e.mgmt, "/api/v1/admin/apps", &op, body)
            .await
            .status,
        201
    );

    let out = e
        .mutate(Method::POST, &e.mgmt, "/auth/logout", &op, json!({}))
        .await;
    // The browser itself must reach the issuer's logout with its cookies, so the answer is the
    // URL to navigate to, never a redirect a fetch would follow.
    assert_eq!((out.status, out.location.as_deref()), (200, None));
    assert!(
        out.body["redirect"]
            .as_str()
            .is_some_and(|l| l.starts_with(&format!("{}/end_session", e.issuer)))
    );
    assert_eq!(
        e.get(&e.mgmt, "/api/v1/me", &op.cookie).await.status,
        401,
        "revoked"
    );
}

#[tokio::test]
async fn non_operators_are_refused_until_promoted() {
    let e = env().await;
    let op = e.login(&e.mgmt, "operator-1").await;
    let user = e.login(&e.mgmt, "user-1").await;
    let me = e.get(&e.mgmt, "/api/v1/me", &user.cookie).await;
    assert_eq!(me.body["is_operator"], false);
    for path in [
        "/api/v1/admin/apps",
        "/api/v1/admin/principals",
        "/api/v1/admin/audit",
        "/api/v1/admin/grants?type=user_app",
    ] {
        let r = e.get(&e.mgmt, path, &user.cookie).await;
        assert_eq!((r.status, r.code()), (403, "forbidden"), "{path}");
        // Extractor refusals carry the request id from the request's scope.
        assert!(r.body["error"]["request_id"].is_string(), "{path}");
    }
    // Operator status is read per request, so promotion applies to the existing session.
    let id = me.body["principal"]["id"].as_str().expect("id").to_owned();
    let r = e
        .mutate(
            Method::PATCH,
            &e.mgmt,
            &format!("/api/v1/admin/principals/{id}"),
            &op,
            json!({"is_operator": true}),
        )
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        e.get(&e.mgmt, "/api/v1/admin/apps", &user.cookie).await.status,
        200
    );
}

#[tokio::test]
async fn revoked_grant_denies_the_next_authorize() {
    let e = env().await;
    let op = e.login(&e.mgmt, "operator-1").await;
    let user = e.login(&e.mgmt, "user-2").await;
    let user_id: uuid::Uuid = e.get(&e.mgmt, "/api/v1/me", &user.cookie).await.body["principal"]["id"]
        .as_str()
        .expect("id")
        .parse()
        .expect("uuid");
    let (app, resource) = (e.app_id.clone(), format!("r{}", e.suffix));
    let r = e
        .mutate(
            Method::POST,
            &e.mgmt,
            "/api/v1/admin/apps",
            &op,
            json!({"id": app, "display_name": "Grants"}),
        )
        .await;
    assert_eq!(r.status, 201);
    sqlx::query("INSERT INTO resources (id, kind, display_name) VALUES ($1, 'sql', 'Reports')")
        .bind(&resource)
        .execute(&e.kernel.db)
        .await
        .expect("resource");

    let grants = [
        json!({"type": "user_app", "principal_id": user_id, "app_id": app}),
        json!({"type": "app_resource", "app_id": app, "resource_id": resource, "operation": "sql.query"}),
        json!({"type": "user_resource", "principal_id": user_id, "resource_id": resource, "operation": "sql.query"}),
    ];
    for g in &grants {
        assert_eq!(
            e.mutate(Method::POST, &e.mgmt, "/api/v1/admin/grants", &op, g.clone())
                .await
                .status,
            201,
            "{g}"
        );
    }
    // An operation must match the resource kind.
    let wrong = json!({"type": "app_resource", "app_id": app, "resource_id": resource, "operation": "model.generate"});
    let r = e
        .mutate(Method::POST, &e.mgmt, "/api/v1/admin/grants", &op, wrong)
        .await;
    assert_eq!((r.status, r.code()), (422, "validation_failed"));

    let mut conn = e.kernel.db.acquire().await.expect("conn");
    authorize(&mut conn, user_id, &app, &resource, Operation::SqlQuery)
        .await
        .expect("granted");

    let r = e
        .mutate(
            Method::DELETE,
            &e.mgmt,
            "/api/v1/admin/grants",
            &op,
            grants[2].clone(),
        )
        .await;
    assert_eq!(r.status, 204);
    let denied = authorize(&mut conn, user_id, &app, &resource, Operation::SqlQuery).await;
    assert_eq!(denied.expect_err("revoked").code, kernel::Code::Forbidden);

    // Both the revocation and the refused kind mismatch are audited.
    let audit = e
        .get(
            &e.mgmt,
            "/api/v1/admin/audit?action=grant.delete&limit=200",
            &op.cookie,
        )
        .await;
    assert!(
        audit.body["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|i| i["detail"]["resource_id"] == resource)
    );
    let refused = e
        .get(
            &e.mgmt,
            "/api/v1/admin/audit?action=grant.create&outcome=refused&limit=200",
            &op.cookie,
        )
        .await;
    let op_id = e.get(&e.mgmt, "/api/v1/me", &op.cookie).await.body["principal"]["id"].clone();
    assert!(
        refused.body["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|i| i["actor"] == op_id)
    );

    // Each filter keeps only matching events, and the cursor continues below the last id.
    let event = audit.body["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|i| i["detail"]["resource_id"] == resource)
        .expect("the revocation")
        .clone();
    // target_id is refused without target_kind (it has no index of its own).
    let alone = format!("/api/v1/admin/audit?target_id={resource}");
    let r = e.get(&e.mgmt, &alone, &op.cookie).await;
    assert_eq!((r.status, r.code()), (422, "validation_failed"));
    for field in ["action", "target_kind", "target_id", "actor", "outcome"] {
        let value = event[field].as_str().expect(field);
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair(field, value).append_pair("limit", "200");
        if field == "target_id" {
            query.append_pair("target_kind", event["target_kind"].as_str().expect("target_kind"));
        }
        let query = query.finish();
        let r = e
            .get(&e.mgmt, &format!("/api/v1/admin/audit?{query}"), &op.cookie)
            .await;
        let items = r.body["items"].as_array().expect("items");
        assert!(items.iter().any(|i| i["id"] == event["id"]), "{field}");
        assert!(items.iter().all(|i| i[field] == event[field]), "{field}");
        let next = e
            .get(
                &e.mgmt,
                &format!("/api/v1/admin/audit?{query}&cursor={}", event["id"]),
                &op.cookie,
            )
            .await;
        let below = next.body["items"].as_array().expect("items");
        assert!(
            below
                .iter()
                .all(|i| i[field] == event[field] && i["id"].as_i64() < event["id"].as_i64()),
            "{field}"
        );
    }
}

#[tokio::test]
async fn anonymous_login_bursts_are_limited_without_writing_rows() {
    let e = env().await;
    let peer = std::net::IpAddr::from([192, 0, 2, 7]);
    let mut statuses = Vec::new();
    let started = std::time::Instant::now();
    for _ in 0..15 {
        let r = e
            .send_from(peer, Method::GET, &e.mgmt, "/auth/login", &[], None)
            .await;
        statuses.push((r.status, r.code().to_owned()));
    }
    // Sign-in starts allow 5 per client, refilling one every 2 minutes: allow the refill earned.
    let refill = started.elapsed().as_secs() as usize / 120 + 1;
    let allowed = statuses.iter().take_while(|s| s.0 == 302).count();
    assert!((5..=5 + refill).contains(&allowed), "{statuses:?}");
    assert!(allowed < 15, "the limiter refused nothing: {statuses:?}");
    assert!(
        statuses[allowed..]
            .iter()
            .all(|s| *s == (503, "overloaded".into())),
        "{statuses:?}"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM login_flows WHERE host = $1")
        .bind(&e.mgmt)
        .fetch_one(&e.kernel.db)
        .await
        .expect("count");
    assert_eq!(rows, allowed as i64, "refused starts insert nothing");
}

#[tokio::test]
async fn login_needs_an_enabled_origin_and_open_flows_are_capped_per_host() {
    let e = env().await;
    let count = |host: String| {
        let db = e.kernel.db.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM login_flows WHERE host = $1")
                .bind(host)
                .fetch_one(&db)
                .await
                .expect("count")
        }
    };

    // An app origin without login has no sign-in routes and writes nothing.
    let r = e
        .send(Method::GET, &e.closed_host, "/_mw/auth/login", &[], None)
        .await;
    assert_eq!((r.status, r.code()), (404, "not_found"));
    assert_eq!(count(e.closed_host.clone()).await, 0);

    // A full app host refuses new starts; the management origin still signs in.
    sqlx::query(
        "INSERT INTO login_flows (state_hash, binding_hash, nonce, pkce_verifier, return_to, host, kind, app_id, expires_at)
         SELECT $1 || g, 'b', 'n', 'v', '/', $1, 'app', $2, now() + interval '10 minutes'
           FROM generate_series(1, 10000) g",
    )
    .bind(&e.app_host)
    .bind(&e.app_id)
    .execute(&e.kernel.db)
    .await
    .expect("fill");
    let r = e
        .send(Method::GET, &e.app_host, "/_mw/auth/login", &[], None)
        .await;
    assert_eq!((r.status, r.code()), (503, "overloaded"));
    assert_eq!(count(e.app_host.clone()).await, 10_000);
    e.start(&e.mgmt).await;
}

#[tokio::test]
async fn prune_removes_old_audit_events_and_sessions_only() {
    let e = env().await;
    let target = format!("prune-{}", e.suffix);
    sqlx::query(
        "INSERT INTO audit_events (at, action, target_kind, target_id, outcome)
         VALUES (now() - interval '31 days', 'old', 'test', $1, 'success'),
                (now() - interval '29 days', 'kept', 'test', $1, 'success')",
    )
    .bind(&target)
    .execute(&e.kernel.db)
    .await
    .expect("insert");
    // Expired and long-revoked sessions go (separate statements); one revoked an hour ago stays.
    sqlx::query(
        "WITH p AS (INSERT INTO principals (id, issuer, subject) VALUES (gen_random_uuid(), 'prune', $1) RETURNING id)
         INSERT INTO sessions (id, token_hash, principal_id, kind, host, csrf_token, expires_at, revoked_at)
         SELECT gen_random_uuid(), $1 || v.host, p.id, 'management', v.host, 'c', now() + v.ttl, now() - v.revoked
           FROM p, (VALUES ('expired', interval '-1 hour', NULL::interval),
                           ('revoked', interval '1 hour', interval '2 days'),
                           ('kept', interval '1 hour', interval '1 hour')) v (host, ttl, revoked)",
    )
    .bind(&target)
    .execute(&e.kernel.db)
    .await
    .expect("insert sessions");
    access::prune(&e.kernel).await;
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT s.host FROM sessions s JOIN principals p ON p.id = s.principal_id WHERE p.subject = $1",
    )
    .bind(&target)
    .fetch_all(&e.kernel.db)
    .await
    .expect("select sessions");
    assert_eq!(sessions, ["kept"]);
    let left: Vec<String> =
        sqlx::query_scalar("SELECT action FROM audit_events WHERE target_id = $1 ORDER BY action")
            .bind(&target)
            .fetch_all(&e.kernel.db)
            .await
            .expect("select");
    assert_eq!(left, ["kept"], "30-day default retention");
}
