//! `POST /api/v1/admin/mcp-upstreams/{id}/discover`: the answer, the refusals that must reach no
//! upstream, and what a hostile upstream can put into an error body or an audit row.

// `mcp_support` compiles the same scaffolding; the double needs it beside itself.
#[allow(dead_code)]
#[path = "../../../fixtures/src/mcp.rs"]
mod fixture;
#[allow(clippy::duplicate_mod)]
#[path = "../../../fixtures/src/serve.rs"]
mod serve;

use axum::{
    body::Body,
    http::{Request, header},
};

use super::*;

fn path(id: &str) -> String {
    format!("{BASE}/{id}/discover")
}

async fn discover(h: &Harness, id: &str) -> (StatusCode, Value) {
    h.admin(Method::POST, &path(id), None).await
}

/// Register an upstream on loopback that sends the bearer credential.
async fn register(h: &Harness, id: &str, url: String) {
    let file = secrets_dir(h).join("discovery-token");
    std::fs::write(&file, SECRET_VALUE).expect("write upstream secret");
    let body = json!({
        "id": id, "display_name": "Discovery", "endpoint_url": url, "allow_private_network": true,
        "auth": { "kind": "bearer", "secret": format!("file:{}", file.display()) }
    });
    let (s, v) = create(h, body).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
}

/// The audit rows after the registration's own, without the elapsed time.
async fn outcomes(h: &Harness, id: &str) -> Vec<Value> {
    let mut rows = audit(h, id).await.split_off(1);
    for row in &mut rows {
        if let Some(detail) = row[2].as_object_mut() {
            detail.remove("elapsed_ms");
        }
    }
    rows
}

async fn stored(h: &Harness, id: &str) -> Value {
    sqlx::query_scalar("SELECT to_jsonb(m) FROM mcp_upstreams m WHERE id = $1")
        .bind(id)
        .fetch_one(&h.db)
        .await
        .expect("stored row")
}

#[tokio::test]
async fn discovery_answers_both_pages_and_changes_nothing() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().unwrap())
        .await
        .expect("fixture");
    let id = format!("up-{}-d", tag(&h));
    let url = format!("http://{addr}/pages");
    register(&h, &id, url.clone()).await;
    let (key_id, token) = h.create_key("discovery", &["model.generate", "sql.query"]).await;
    let list_tools = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    let (_, _, mcp_before) = h.mcp(&h.app_host, &token, list_tools.clone()).await;
    let before = stored(&h, &id).await;

    let (s, v) = discover(&h, &id).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let schema = json!({ "type": "object", "properties": {} });
    assert_eq!(
        v,
        json!({
            "id": id, "protocol_version": "2025-11-25", "pages": 2,
            "tools": [
                { "name": "alpha", "description": "First", "input_schema": schema },
                { "name": "beta", "description": "Second", "input_schema": schema },
            ]
        })
    );
    let seen = rec.all();
    let methods: Vec<&str> = seen.iter().map(|s| s.method.as_str()).collect();
    let expected = [
        "initialize",
        "notifications/initialized",
        "tools/list",
        "tools/list",
    ];
    assert_eq!(methods, expected);
    let bearer = format!("Bearer {SECRET_VALUE}");
    assert!(
        seen.iter()
            .all(|s| s.authorization.as_deref() == Some(bearer.as_str())),
        "the stored credential is sent"
    );
    let attempt = json!({ "endpoint_url": url, "allow_private_network": true });
    assert_eq!(
        outcomes(&h, &id).await,
        vec![
            json!(["mcp_upstream.discover_attempt", "success", attempt]),
            json!(["mcp_upstream.discover", "success", { "pages": 2, "tools": 2 }]),
        ]
    );

    assert_eq!(stored(&h, &id).await, before, "discovery stores nothing");
    let (_, _, mcp_after) = h.mcp(&h.app_host, &token, list_tools).await;
    assert_eq!(mcp_after, mcp_before, "discovery exposes nothing");
    assert_eq!(rec.total(), 4, "nothing else contacts the upstream");
    let revoke = format!("/api/v1/admin/api-keys/{key_id}/revoke");
    let (s, v) = h.admin(Method::POST, &revoke, Some(json!({}))).await;
    assert!(s.is_success(), "revoke key: {s} {v}");
    cleanup(&h).await;
}

/// No capability, no CSRF token, a row that no longer passes the egress rules and a name that
/// resolves to a refused address: the upstream sees no connection.
#[tokio::test]
async fn refused_discovery_makes_no_connection() {
    let h = mcp_support::setup().await;
    let (addr, count) = counted_listener().await;
    let id = format!("up-{}-r", tag(&h));
    register(&h, &id, format!("http://{addr}/mcp")).await;

    let (token, csrf) = (format!("user-{}", tag(&h)), "user-csrf");
    sqlx::query(
        "INSERT INTO sessions (id, token_hash, principal_id, kind, host, csrf_token, expires_at)
         VALUES ($1, $2, $3, 'management', $4, $5, now() + interval '1 hour')",
    )
    .bind(sqlx::types::Uuid::new_v4())
    .bind(kernel::sha256_hex(&token))
    .bind(h.user_id)
    .bind(&h.mgmt_host)
    .bind(csrf)
    .execute(&h.db)
    .await
    .expect("user session");
    let user = format!("mw_session={token}");
    for (cookie, csrf, code) in [
        (&user, Some(csrf), "forbidden"),
        (&h.op_cookie, None, "csrf_failed"),
    ] {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(path(&id))
            .header(header::HOST, &h.mgmt_host)
            .header(header::ORIGIN, format!("http://{}", h.mgmt_host))
            .header(header::COOKIE, cookie)
            .extension(axum::extract::ConnectInfo(SocketAddr::from((
                [127, 0, 0, 1],
                40002,
            ))));
        if let Some(csrf) = csrf {
            req = req.header("x-csrf-token", csrf);
        }
        let (s, _, body) = h.send(req.body(Body::empty()).expect("request")).await;
        let body: Value = serde_json::from_slice(&body).expect("error body");
        assert_refused((s, body), StatusCode::FORBIDDEN, code, None);
    }
    assert!(outcomes(&h, &id).await.is_empty(), "refused before the handler");

    // The API refuses such rows, so write them past it. `https` leaves only the address to refuse.
    let set = "UPDATE mcp_upstreams SET allow_private_network = false, endpoint_url = $2 WHERE id = $1";
    let by_name = format!("https://localhost:{}/mcp", addr.port());
    for (url, status, code) in [
        (
            format!("https://{addr}/mcp"),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
        (by_name.clone(), StatusCode::BAD_GATEWAY, "upstream_failed"),
    ] {
        sqlx::query(set)
            .bind(&id)
            .bind(url)
            .execute(&h.db)
            .await
            .expect("move row");
        assert_refused(discover(&h, &id).await, status, code, None);
    }
    let attempt = json!({ "endpoint_url": by_name, "allow_private_network": false });
    assert_eq!(
        outcomes(&h, &id).await,
        vec![
            json!(["mcp_upstream.discover", "refused", { "code": "validation_failed", "reason": "registration" }]),
            json!(["mcp_upstream.discover_attempt", "success", attempt]),
            json!(["mcp_upstream.discover", "refused", { "code": "upstream_failed", "reason": "not_connected" }]),
        ]
    );
    assert_untouched(addr, &count).await;
    cleanup(&h).await;
}

/// `slow` runs the whole 10-second limit.
#[tokio::test]
async fn upstream_failures_leak_no_secret_or_payload() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().unwrap())
        .await
        .expect("fixture");
    for (n, (case, reason)) in [
        ("redirect", "http"),
        ("oversize", "unreadable"),
        ("slow", "timeout"),
        ("cycle", "cursor"),
        ("rpc-error", "rpc_error"),
        ("echo", "credential_echo"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("up-{}-f{n}", tag(&h));
        register(&h, &id, format!("http://{addr}/{case}")).await;
        let body = tokio::time::timeout(Duration::from_secs(20), discover(&h, &id))
            .await
            .expect("bounded");
        let text = body.1.to_string();
        assert_refused(body, StatusCode::BAD_GATEWAY, "upstream_failed", None);
        let rows = outcomes(&h, &id).await;
        let refused = json!({ "code": "upstream_failed", "reason": reason });
        assert_eq!(
            rows.last(),
            Some(&json!(["mcp_upstream.discover", "refused", refused])),
            "{case}"
        );
        let audited = Value::from(rows).to_string();
        for leak in [SECRET_VALUE, fixture::MARKER] {
            assert!(!text.contains(leak) && !audited.contains(leak), "{case}");
        }
        let seen = rec.all();
        assert!(
            seen.last().is_some_and(|s| s.path == format!("/{case}")),
            "{case} reached"
        );
    }
    assert!(
        rec.all().iter().all(|s| s.path != "/pages"),
        "no redirect followed"
    );
    cleanup(&h).await;
}
