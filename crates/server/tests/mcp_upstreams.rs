//! Operator CRUD of upstream MCP registrations (`/api/v1/admin/mcp-upstreams`): redaction, audit,
//! egress and secret scope checks, and proof that a registration is inert (no outbound
//! connection, no change to `/mcp`). The operator-only check is `admin_operator_wiring`'s. The one
//! action that contacts an upstream is tested in `discovery`.

#![allow(clippy::unwrap_used)]

// The harness carries SQL and model helpers this suite does not use.
#[path = "mcp_upstreams/discovery.rs"]
mod discovery;
#[allow(dead_code)]
mod mcp_support;

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::http::{Method, StatusCode};
use mcp_support::Harness;
use serde_json::{Value, json};

const BASE: &str = "/api/v1/admin/mcp-upstreams";
const PUBLIC_URL: &str = "https://mcp.example.test/mcp";
/// Sent to an upstream only by discovery; must not appear in any response or audit row.
const SECRET_VALUE: &str = "upstream-token-value-7f3a";

fn tag(h: &Harness) -> &str {
    h.app_id.strip_prefix("mcpapp-").expect("harness app id")
}

/// The harness's `connection_secrets_dir`, spelled as its config spells it (the scope is lexical).
fn secrets_dir(h: &Harness) -> PathBuf {
    std::env::temp_dir()
        .join(format!("kg-mcp-test-{}", tag(h)))
        .join("secrets")
}

async fn create(h: &Harness, body: Value) -> (StatusCode, Value) {
    h.admin(Method::POST, BASE, Some(body)).await
}

async fn patch(h: &Harness, id: &str, body: Value) -> (StatusCode, Value) {
    h.admin(Method::PATCH, &format!("{BASE}/{id}"), Some(body)).await
}

async fn delete(h: &Harness, id: &str) -> (StatusCode, Value) {
    h.admin(Method::DELETE, &format!("{BASE}/{id}"), None).await
}

fn assert_refused((status, body): (StatusCode, Value), want: StatusCode, code: &str, field: Option<&str>) {
    assert_eq!(status, want, "{body}");
    assert_eq!(body["error"]["code"], code, "{body}");
    assert_eq!(body["error"]["field"].as_str(), field, "{body}");
}

fn assert_invalid(got: (StatusCode, Value), field: &str) {
    assert_refused(
        got,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_failed",
        Some(field),
    );
}

/// `[action, outcome, detail]` of every audit event on one registration, oldest first.
async fn audit(h: &Harness, id: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT jsonb_build_array(action, outcome, detail) FROM audit_events
          WHERE target_kind = 'mcp_upstream' AND target_id = $1 AND request_id IS NOT NULL ORDER BY at, id",
    )
    .bind(id)
    .fetch_all(&h.db)
    .await
    .expect("audit events")
}

async fn exists(h: &Harness, id: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mcp_upstreams WHERE id = $1)")
        .bind(id)
        .fetch_one(&h.db)
        .await
        .expect("row lookup")
}

/// Drops the harness's SQL reader role from the shared cluster.
async fn cleanup(h: &Harness) {
    let role = &h.reader_role;
    let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "REASSIGN OWNED BY {role} TO CURRENT_USER; DROP OWNED BY {role}; DROP ROLE IF EXISTS {role}"
    )))
    .execute(&h.db)
    .await;
}

/// A loopback listener that counts accepted connections and closes each one.
async fn counted_listener() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("listener address");
    let count = Arc::new(AtomicUsize::new(0));
    let accepted = count.clone();
    tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            accepted.fetch_add(1, Ordering::SeqCst);
        }
    });
    (addr, count)
}

/// The listener saw nothing until now. Connections are accepted in order, so the one made here is
/// counted last: a total of 1 means no earlier connection was waiting, and that the counter works.
async fn assert_untouched(addr: SocketAddr, count: &AtomicUsize) {
    assert_eq!(count.load(Ordering::SeqCst), 0, "an outbound connection was made");
    let _control = tokio::net::TcpStream::connect(addr).await.expect("control");
    tokio::time::timeout(Duration::from_secs(5), async {
        while count.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("control connection counted");
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "only the control connection arrived"
    );
}

#[tokio::test]
async fn upstream_crud_round_trip_is_paged_redacted_and_audited() {
    let h = mcp_support::setup().await;
    let (a, b) = (format!("up-{}-a", tag(&h)), format!("up-{}-b", tag(&h)));
    let unset_ref = "env:KUROKEEP_CONN_MCP_UPSTREAM_TEST_UNSET";
    let file = secrets_dir(&h).join("upstream-token");
    std::fs::write(&file, SECRET_VALUE).expect("write upstream secret");
    let set_ref = format!("file:{}", file.display());

    let (s, v) = create(
        &h,
        json!({
            "id": a, "display_name": "Upstream A", "endpoint_url": PUBLIC_URL,
            "auth": { "kind": "bearer", "secret": unset_ref }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["id"], a);
    assert_eq!(v["display_name"], "Upstream A");
    assert_eq!(v["endpoint_url"], PUBLIC_URL);
    assert_eq!(v["allow_private_network"], false);
    assert_eq!(v["enabled"], false);
    assert_eq!(
        v["auth"],
        json!({ "kind": "bearer", "secret": { "ref": unset_ref, "set": false } })
    );
    let (s, v) = create(
        &h,
        json!({ "id": b, "display_name": "Upstream B", "endpoint_url": PUBLIC_URL, "enabled": false }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["auth"], json!({ "kind": "none", "secret": null }));

    // Refusals: a taken id, a bad id or name, an unknown field, an empty patch, a missing row.
    let taken = json!({ "id": a, "display_name": "Again", "endpoint_url": PUBLIC_URL });
    assert_refused(
        create(&h, taken).await,
        StatusCode::CONFLICT,
        "conflict",
        Some("/id"),
    );
    let bad_id = json!({ "id": "Bad_Id", "display_name": "Bad", "endpoint_url": PUBLIC_URL });
    assert_invalid(create(&h, bad_id).await, "/id");
    let blank = json!({ "id": format!("up-{}-x", tag(&h)), "display_name": " ", "endpoint_url": PUBLIC_URL });
    assert_invalid(create(&h, blank).await, "/display_name");
    assert_invalid(
        patch(&h, &a, json!({ "display_name": " " })).await,
        "/display_name",
    );
    let unknown = json!({ "id": format!("up-{}-x", tag(&h)), "display_name": "X", "endpoint_url": PUBLIC_URL, "tools": [] });
    assert_eq!(create(&h, unknown).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        patch(&h, &a, json!({ "id": b })).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_refused(
        patch(&h, &a, json!({})).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_failed",
        None,
    );
    let missing = format!("up-{}-none", tag(&h));
    assert_refused(
        patch(&h, &missing, json!({ "display_name": "X" })).await,
        StatusCode::NOT_FOUND,
        "not_found",
        None,
    );
    assert_refused(
        delete(&h, &missing).await,
        StatusCode::NOT_FOUND,
        "not_found",
        None,
    );
    assert_eq!(
        audit(&h, &missing).await,
        vec![
            json!(["mcp_upstream.update", "refused", { "code": "not_found" }]),
            json!(["mcp_upstream.delete", "refused", { "code": "not_found" }]),
        ]
    );

    // Patches merge: an omitted field keeps its value.
    let new_url = "https://mcp2.example.test/mcp";
    let (s, v) = patch(
        &h,
        &a,
        json!({ "endpoint_url": new_url, "auth": { "kind": "bearer", "secret": set_ref } }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["display_name"], "Upstream A");
    assert_eq!(v["endpoint_url"], new_url);
    assert_eq!(
        v["auth"],
        json!({ "kind": "bearer", "secret": { "ref": set_ref, "set": true } })
    );
    let (s, v) = patch(&h, &a, json!({ "display_name": "Renamed", "enabled": false })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["display_name"], "Renamed");
    assert_eq!(v["endpoint_url"], new_url);
    assert_eq!(v["enabled"], false);

    // Paged by id. The database is shared, so start just before this test's own ids.
    let cursor = format!("up-{}-", tag(&h));
    let (s, page) = h
        .admin(Method::GET, &format!("{BASE}?limit=1&cursor={cursor}"), None)
        .await;
    assert_eq!(s, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().expect("items").len(), 1);
    assert_eq!(page["items"][0]["id"], a);
    assert_eq!(
        page["items"][0]["auth"]["secret"],
        json!({ "ref": set_ref, "set": true })
    );
    assert_eq!(page["next_cursor"], a);
    let (_, page) = h
        .admin(Method::GET, &format!("{BASE}?limit=1&cursor={a}"), None)
        .await;
    assert_eq!(page["items"][0]["id"], b);
    let (s, _, raw) = h
        .admin_raw(Method::GET, &format!("{BASE}?limit=200&cursor={cursor}"), None)
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        !String::from_utf8_lossy(&raw).contains(SECRET_VALUE),
        "secret value listed"
    );

    for id in [&a, &b] {
        let (s, v) = delete(&h, id).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v, json!({ "deleted": true, "id": id }));
        assert!(!exists(&h, id).await);
    }

    let events = audit(&h, &a).await;
    let created = json!({ "endpoint_url": PUBLIC_URL, "allow_private_network": false, "enabled": false });
    let moved = json!({
        "fields": ["endpoint_url", "auth"],
        "endpoint_url": { "old": PUBLIC_URL, "new": new_url }
    });
    assert_eq!(
        events,
        vec![
            json!(["mcp_upstream.create", "success", created]),
            json!(["mcp_upstream.create", "refused", { "code": "conflict" }]),
            json!(["mcp_upstream.update", "refused", { "code": "validation_failed" }]),
            json!(["mcp_upstream.update", "refused", { "code": "validation_failed" }]),
            json!(["mcp_upstream.update", "success", moved]),
            json!(["mcp_upstream.update", "success", { "fields": ["display_name", "enabled"] }]),
            json!(["mcp_upstream.delete", "success", {}]),
        ],
        "audit carries no auth block or secret reference"
    );
    cleanup(&h).await;
}

#[tokio::test]
async fn enabling_bad_auth_and_unsafe_endpoints_fail_closed() {
    let h = mcp_support::setup().await;
    let id = format!("up-{}-s", tag(&h));
    let secret = "env:KUROKEEP_CONN_MCP_UPSTREAM_TEST_UNSET";
    let bearer = json!({ "kind": "bearer", "secret": secret });
    let body = |url: &str, auth: Value, private: bool| {
        json!({
            "id": id, "display_name": "Safety", "endpoint_url": url, "auth": auth,
            "allow_private_network": private
        })
    };
    let none = || json!({ "kind": "none" });

    let mut enabled = body(PUBLIC_URL, none(), false);
    enabled["enabled"] = json!(true);
    assert_invalid(create(&h, enabled).await, "/enabled");

    let (host_ref, outside) = ("env:DATABASE_URL", "file:/etc/hosts");
    for (auth, field) in [
        (json!({ "kind": "bearer", "secret": host_ref }), "/auth/secret"),
        (json!({ "kind": "bearer", "secret": outside }), "/auth/secret"),
        (json!({ "kind": "bearer" }), "/auth/secret"),
        (json!({ "kind": "none", "secret": secret }), "/auth/secret"),
        (
            json!({ "kind": "bearer", "secret": secret, "header": "x-key" }),
            "/auth/header",
        ),
        (
            json!({ "kind": "api_key_header", "secret": secret, "header": "x-key" }),
            "/auth/kind",
        ),
        (json!({ "kind": "basic", "secret": secret }), "/auth/kind"),
        (json!({ "kind": "api_key", "secret": secret }), "/auth/kind"),
    ] {
        assert_invalid(create(&h, body(PUBLIC_URL, auth, false)).await, field);
    }
    for (url, auth, private) in [
        ("https://10.0.0.5/mcp", none(), false),
        ("https://127.0.0.1/mcp", none(), false),
        ("http://mcp.example.test/mcp", none(), false),
        ("http://10.0.0.5/mcp", bearer.clone(), true),
        ("http://mcp.example.test/mcp", bearer.clone(), true),
        ("http://169.254.169.254/latest/meta-data", none(), true),
        ("http://[fd00:ec2::254]/", none(), true),
        ("http://[fe80::1]/mcp", none(), true),
        ("https://user:pw@mcp.example.test/mcp", none(), false),
        ("https://mcp.example.test/mcp?key=1", none(), false),
        ("ftp://mcp.example.test/", none(), false),
        ("https://mcp.example.test/a\u{0}b", none(), false),
    ] {
        assert_invalid(create(&h, body(url, auth, private)).await, "/endpoint_url");
    }
    assert!(!exists(&h, &id).await, "refused creates store nothing");

    // A patch is checked against the stored row, not alone: each of these is fine by itself.
    let (s, v) = create(&h, body("http://10.0.0.5/mcp", none(), true)).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_invalid(
        patch(&h, &id, json!({ "allow_private_network": false })).await,
        "/endpoint_url",
    );
    assert_invalid(patch(&h, &id, json!({ "auth": bearer })).await, "/endpoint_url");
    assert_invalid(
        patch(&h, &id, json!({ "endpoint_url": "http://169.254.169.254/" })).await,
        "/endpoint_url",
    );
    assert_invalid(patch(&h, &id, json!({ "enabled": true })).await, "/enabled");
    let unscoped = json!({ "endpoint_url": PUBLIC_URL, "auth": { "kind": "bearer", "secret": host_ref } });
    assert_invalid(patch(&h, &id, unscoped).await, "/auth/secret");
    let unchanged: bool = sqlx::query_scalar(
        "SELECT endpoint_url = 'http://10.0.0.5/mcp' AND auth->>'kind' = 'none' AND allow_private_network
                AND NOT enabled AND updated_at = created_at
           FROM mcp_upstreams WHERE id = $1",
    )
    .bind(&id)
    .fetch_one(&h.db)
    .await
    .expect("stored row");
    assert!(unchanged, "refused patches change nothing");

    // Writes past the API cannot enable a row either.
    let forced = sqlx::query("UPDATE mcp_upstreams SET enabled = true WHERE id = $1")
        .bind(&id)
        .execute(&h.db)
        .await
        .expect_err("the table check keeps rows disabled");
    let code = forced
        .as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned());
    assert_eq!(code.as_deref(), Some("23514"));

    assert_eq!(delete(&h, &id).await.0, StatusCode::OK);
    cleanup(&h).await;
}

#[tokio::test]
async fn a_registration_is_inert_for_crud_and_mcp() {
    let h = mcp_support::setup().await;
    let (addr, count) = counted_listener().await;
    let (key_id, token) = h.create_key("inert", &["model.generate", "sql.query"]).await;
    let list_tools = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    let (s, _, before) = h.mcp(&h.app_host, &token, list_tools.clone()).await;
    assert_eq!(s, StatusCode::OK, "{before}");
    assert!(
        !before["result"]["tools"].as_array().expect("tools").is_empty(),
        "control: the key sees granted tools"
    );

    let id = format!("up-{}-i", tag(&h));
    let file = secrets_dir(&h).join("inert-token");
    std::fs::write(&file, SECRET_VALUE).expect("write upstream secret");
    let (s, v) = create(
        &h,
        json!({
            "id": id, "display_name": "Inert", "endpoint_url": format!("http://{addr}/mcp"),
            "auth": { "kind": "bearer", "secret": format!("file:{}", file.display()) },
            "allow_private_network": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let before_id = id.strip_suffix('i').expect("id suffix");
    let (s, page) = h
        .admin(Method::GET, &format!("{BASE}?limit=1&cursor={before_id}"), None)
        .await;
    assert_eq!(
        (s, &page["items"][0]["id"]),
        (StatusCode::OK, &json!(id)),
        "{page}"
    );
    let moved = json!({ "endpoint_url": format!("http://{addr}/mcp/v2") });
    assert_eq!(patch(&h, &id, moved).await.0, StatusCode::OK);

    let (s, _, after) = h.mcp(&h.app_host, &token, list_tools.clone()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(after, before, "registering an upstream changes no tool");
    for (name, code) in [
        (id.clone(), -32602),
        (format!("{id}__echo"), -32602),
        (format!("mcp__{id}__echo"), -32602),
        (format!("upstream__{id}__echo"), -32602),
        // The upstream's id is not a resource, so the governed prefixes do not reach it.
        (format!("sql__{id}__echo"), -32002),
    ] {
        let call = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": name, "arguments": {} }
        });
        let (s, _, v) = h.mcp(&h.app_host, &token, call).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["error"]["code"], code, "{name}: {v}");
        assert!(v.get("result").is_none(), "{name}: {v}");
    }

    assert_eq!(delete(&h, &id).await.0, StatusCode::OK);
    let (_, _, gone) = h.mcp(&h.app_host, &token, list_tools).await;
    assert_eq!(gone, before);
    assert_untouched(addr, &count).await;
    // A live key would count in the `kurokeep_active_api_keys` gauge of a suite on this database.
    let revoke = format!("/api/v1/admin/api-keys/{key_id}/revoke");
    let (s, v) = h.admin(Method::POST, &revoke, Some(json!({}))).await;
    assert!(s.is_success(), "revoke key: {s} {v}");
    cleanup(&h).await;
}
