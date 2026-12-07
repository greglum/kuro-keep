//! Upstream MCP tools on `/mcp`: sync pins each tool by hash, an operator approves that hash, and
//! a key reaches a tool only with the `mcp.call` scope, app access, an app grant and a user or
//! group grant on that one tool. Calls send the upstream's credential, never the caller's. The
//! guardrail, rug-pull and hostile-upstream cases are in `guards`, the checks around the
//! upstream handshake in `handshake`, the one fallback from a modern call in `fallback`, and
//! tool names and paging in `listing`.

mod fallback;
mod guards;
mod handshake;
mod listing;

use std::path::PathBuf;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::fixtures::mcp as fixture;
use crate::mcp_support::{self, Harness};

const BASE: &str = "/api/v1/admin/mcp-upstreams";
/// The upstream's credential: sent to the upstream only, never shown.
const SECRET_VALUE: &str = "proxy-upstream-token-5b1e";

fn tag(h: &Harness) -> &str {
    h.app_id.strip_prefix("mcpapp-").expect("harness app id")
}

fn secrets_dir(h: &Harness) -> PathBuf {
    std::env::temp_dir()
        .join(format!("kg-mcp-test-{}", tag(h)))
        .join("secrets")
}

/// Register an enabled upstream on loopback that sends the bearer credential.
async fn register(h: &Harness, id: &str, url: String) {
    let file = secrets_dir(h).join("proxy-token");
    std::fs::write(&file, SECRET_VALUE).expect("write upstream secret");
    let body = json!({
        "id": id, "display_name": "Proxy", "endpoint_url": url, "allow_private_network": true,
        "auth": { "kind": "bearer", "secret": format!("file:{}", file.display()) }, "enabled": true
    });
    let (s, v) = h.admin(Method::POST, BASE, Some(body)).await;
    assert_eq!((s, &v["enabled"]), (StatusCode::CREATED, &json!(true)), "{v}");
}

async fn sync(h: &Harness, id: &str) -> (StatusCode, Value) {
    h.admin(Method::POST, &format!("{BASE}/{id}/sync"), None).await
}

/// The pinned tool as the operator sees it.
async fn tool(h: &Harness, id: &str, name: &str) -> Value {
    let (s, v) = h.admin(Method::GET, &format!("{BASE}/{id}/tools"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let items = v["items"].as_array().expect("items");
    items
        .iter()
        .find(|t| t["tool_name"] == name)
        .cloned()
        .expect("tool listed")
}

async fn set_approval(h: &Harness, id: &str, name: &str, body: Value) -> (StatusCode, Value) {
    h.admin(Method::PATCH, &format!("{BASE}/{id}/tools/{name}"), Some(body))
        .await
}

/// Approve the definition the tool has now.
async fn approve(h: &Harness, id: &str, name: &str) {
    let current = tool(h, id, name).await;
    let body = json!({
        "approved": true, "expected_sha256": current["definition_sha256"],
        "expected_upstream_updated_at": current["upstream_updated_at"]
    });
    let (s, v) = set_approval(h, id, name, body).await;
    assert_eq!((s, &v["approved"]), (StatusCode::OK, &json!(true)), "{v}");
}

async fn grant(
    h: &Harness,
    method: Method,
    id: &str,
    kind: &str,
    target: &str,
    name: &str,
) -> (StatusCode, Value) {
    let body = json!({ "kind": kind, "target_id": target, "tool_name": name });
    h.admin(method, &format!("{BASE}/{id}/grants"), Some(body)).await
}

/// Approve `name` and grant it to the harness app and user.
async fn ready(h: &Harness, id: &str, name: &str) {
    approve(h, id, name).await;
    let user = h.user_id.to_string();
    for (kind, target) in [("app", h.app_id.as_str()), ("user", user.as_str())] {
        let (s, v) = grant(h, Method::POST, id, kind, target, name).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
    }
}

async fn call(h: &Harness, token: &str, name: &str, args: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": name, "arguments": args }
    });
    let (s, _, v) = h.mcp(&h.app_host, token, body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

/// The upstream tool names `tools/list` gives this key.
async fn listed(h: &Harness, token: &str) -> Vec<Value> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    let (_, _, v) = h.mcp(&h.app_host, token, body).await;
    let tools = v["result"]["tools"].as_array().expect("tools").clone();
    tools
        .into_iter()
        .filter(|t| t["name"].as_str().is_some_and(|n| n.starts_with("upstream__")))
        .collect()
}

/// The answer was refused as an unknown tool, the one answer that reveals nothing.
fn assert_unknown(v: &Value) {
    assert_eq!(v["error"]["code"], -32602, "{v}");
    assert_eq!(v["error"]["message"], "Unknown MCP tool.", "{v}");
}

/// Revoke the keys (a live key would count in a suite's active key gauge) and drop the SQL role.
async fn finish(h: &Harness, keys: &[&str]) {
    for key_id in keys {
        let revoke = format!("/api/v1/admin/api-keys/{key_id}/revoke");
        let (s, v) = h.admin(Method::POST, &revoke, Some(json!({}))).await;
        assert!(s.is_success(), "revoke key: {s} {v}");
    }
    let role = &h.reader_role;
    let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "REASSIGN OWNED BY {role} TO CURRENT_USER; DROP OWNED BY {role}; DROP ROLE IF EXISTS {role}"
    )))
    .execute(&h.db)
    .await;
}

#[tokio::test]
async fn mcp_upstream_tool_runs_only_when_pinned_approved_and_granted_three_ways() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-p", tag(&h));
    register(&h, &id, format!("http://{addr}/tools")).await;
    let (s, v) = sync(&h, &id).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let counts = json!({ "added": 6, "changed": 0, "removed": 0, "unapproved": 0 });
    assert_eq!(v["sync"], counts);
    let echo = tool(&h, &id, "echo").await;
    assert_eq!(
        (&echo["approved"], &echo["drifted"]),
        (&json!(false), &json!(false))
    );
    assert_eq!(echo["input_schema"]["required"], json!(["text"]));
    assert_eq!(echo["definition_sha256"].as_str().map(str::len), Some(64));
    let (key_id, token) = h.create_key("proxy", &["mcp.call"]).await;
    let (plain_id, plain) = h.create_key("plain", &["model.generate"]).await;
    let name = format!("upstream__{id}__echo");
    let hi = json!({ "text": "hi" });

    // Not approved: invisible and refused.
    assert!(listed(&h, &token).await.is_empty());
    assert_unknown(&call(&h, &token, &name, hi.clone()).await);
    // Approval needs the reviewed hash, and only the current one.
    let (s, v) = set_approval(&h, &id, "echo", json!({ "approved": true })).await;
    assert_eq!(
        (s, &v["error"]["field"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &json!("/expected_sha256"))
    );
    let stale = json!({ "approved": true, "expected_sha256": "0".repeat(64) });
    assert_eq!(set_approval(&h, &id, "echo", stale).await.0, StatusCode::CONFLICT);
    approve(&h, &id, "echo").await;
    // Approved but not granted, then each grant alone, is not enough.
    assert_unknown(&call(&h, &token, &name, hi.clone()).await);
    let (s, v) = grant(&h, Method::POST, &id, "app", &h.app_id, "echo").await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(
        grant(&h, Method::POST, &id, "app", &h.app_id, "echo").await.0,
        StatusCode::OK
    );
    assert!(listed(&h, &token).await.is_empty());
    let user = h.user_id.to_string();
    assert_eq!(
        grant(&h, Method::POST, &id, "user", &user, "echo").await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        grant(&h, Method::POST, &id, "app", "no-such-app", "echo").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        grant(&h, Method::POST, &id, "user", &user, "nope").await.0,
        StatusCode::NOT_FOUND
    );

    // Listed from the pinned copy, and called with the upstream's credential.
    let tools = listed(&h, &token).await;
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert_eq!(tools[0]["name"], name);
    assert_eq!(tools[0]["description"], "Repeat the text.");
    assert_eq!(tools[0]["inputSchema"], echo["input_schema"]);
    assert_eq!(tools[0]["annotations"], json!({ "readOnlyHint": true }));
    let v = call(&h, &token, &name, hi.clone()).await;
    assert_eq!(
        v["result"]["content"],
        json!([{ "type": "text", "text": "hi" }]),
        "{v}"
    );
    assert_eq!(v["result"]["structuredContent"], json!({ "echo": "hi" }));
    assert_eq!(v["result"]["isError"], false);
    let sent = rec
        .all()
        .into_iter()
        .rfind(|s| s.method == "tools/call")
        .expect("sent");
    assert_eq!(sent.params, json!({ "name": "echo", "arguments": hi }));
    assert_eq!(sent.authorization, Some(format!("Bearer {SECRET_VALUE}")));

    let label = format!("mcp:{id}");
    let (status, page) = h
        .admin(
            Method::GET,
            &format!("/api/v1/admin/requests?resource={label}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let items = page["items"].as_array().expect("request items");
    assert_eq!(items.len(), 1, "{page}");
    let row = &items[0];
    assert_eq!(row["resource_id"], label);
    assert_eq!(row["operation"], "mcp.call");
    assert_eq!(row["outcome"], "ok");
    let request_id = row["id"].as_str().expect("request id");
    let (status, _, body) = h
        .admin_raw(
            Method::POST,
            "/api/v1/admin/requests/export",
            Some(json!({ "resource": label })),
        )
        .await;
    let csv = std::str::from_utf8(&body).expect("UTF-8 CSV");
    assert_eq!(status, StatusCode::OK, "{csv}");
    let lines: Vec<_> = csv.lines().collect();
    assert_eq!(lines.len(), 2, "{csv}");
    assert_eq!(lines[1].split(',').next(), Some(request_id), "{csv}");
    assert!(lines[1].contains(&format!(",{label},,mcp.call,ok,")), "{csv}");

    let (status, _) = h
        .admin(Method::GET, "/api/v1/admin/requests?resource=mcp:BAD", None)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, error) = h
        .admin(
            Method::POST,
            "/api/v1/admin/requests/export",
            Some(json!({ "resource": "mcp:BAD" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
    assert_eq!(error["error"]["field"], "/resource");

    // Arguments must fit the pinned schema; nothing is sent otherwise.
    let before = rec.total();
    for bad in [
        json!({ "text": "x".repeat(65) }),
        json!({ "text": "hi", "more": 1 }),
        json!({}),
    ] {
        let v = call(&h, &token, &name, bad).await;
        assert_eq!(v["error"]["code"], -32602, "{v}");
    }
    assert_eq!(rec.total(), before, "refused arguments reach no upstream");

    // The scope, app access, and each grant are all needed.
    assert!(listed(&h, &plain).await.is_empty());
    assert_unknown(&call(&h, &plain, &name, hi.clone()).await);
    let access = "DELETE FROM user_app_access WHERE principal_id = $1 AND app_id = $2";
    sqlx::query(access)
        .bind(h.user_id)
        .bind(&h.app_id)
        .execute(&h.db)
        .await
        .expect("sql");
    assert_eq!(call(&h, &token, &name, hi.clone()).await["error"]["code"], -32002);
    let back = "INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)";
    sqlx::query(back)
        .bind(h.user_id)
        .bind(&h.app_id)
        .execute(&h.db)
        .await
        .expect("sql");
    let (s, v) = grant(&h, Method::DELETE, &id, "user", &user, "echo").await;
    assert_eq!((s, &v["changed"]), (StatusCode::OK, &json!(1)), "{v}");
    assert_unknown(&call(&h, &token, &name, hi.clone()).await);
    // A group grant stands in for the user grant.
    let group = format!("grp-{}", tag(&h));
    sqlx::query("INSERT INTO groups (id, display_name) VALUES ($1, $1)")
        .bind(&group)
        .execute(&h.db)
        .await
        .expect("sql");
    let member = "INSERT INTO group_members (group_id, principal_id, source) VALUES ($1, $2, 'manual')";
    sqlx::query(member)
        .bind(&group)
        .bind(h.user_id)
        .execute(&h.db)
        .await
        .expect("sql");
    assert_eq!(
        grant(&h, Method::POST, &id, "group", &group, "echo").await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        call(&h, &token, &name, hi.clone()).await["result"]["isError"],
        false
    );
    let (s, grants) = h.admin(Method::GET, &format!("{BASE}/{id}/grants"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(grants["app_grants"][0]["app_id"], h.app_id);
    assert_eq!(grants["group_grants"][0]["group_id"], group);
    assert_eq!(grants["user_grants"], json!([]));

    // The name is matched whole: a tool name holding `__` is one tool, and its prefix is none.
    ready(&h, &id, "x__y").await;
    let v = call(&h, &token, &format!("upstream__{id}__x__y"), json!({})).await;
    assert_eq!(v["result"]["content"][0]["text"], "called x__y", "{v}");
    assert_unknown(&call(&h, &token, &format!("upstream__{id}__x"), json!({})).await);
    assert_unknown(&call(&h, &token, &format!("upstream__{id}_x__y"), json!({})).await);

    // A disabled upstream serves nothing.
    let off = h
        .admin(
            Method::PATCH,
            &format!("{BASE}/{id}"),
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(off.0, StatusCode::OK);
    assert!(listed(&h, &token).await.is_empty());
    assert_unknown(&call(&h, &token, &name, hi).await);

    // The record holds ids, hash, outcome and duration only.
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT resource_id, outcome FROM resource_requests WHERE app_id = $1 AND operation = 'mcp.call' ORDER BY started_at",
    )
    .bind(&h.app_id)
    .fetch_all(&h.db)
    .await
    .expect("sql");
    assert_eq!(rows.first(), Some(&(label.clone(), "ok".to_owned())), "{rows:?}");
    assert!(
        rows.iter()
            .any(|r| r == &(label.clone(), "validation_failed".to_owned()))
    );
    let audited: Vec<Value> = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE action = 'mcp_upstream_tool.call' AND target_id = $1",
    )
    .bind(format!("{id}/echo"))
    .fetch_all(&h.db)
    .await
    .expect("sql");
    assert_eq!(audited.len(), 2, "{audited:?}");
    let keys: Vec<&String> = audited[0].as_object().expect("detail object").keys().collect();
    assert_eq!(
        keys,
        [
            "definition_sha256",
            "duration_ms",
            "outcome",
            "tool_name",
            "upstream_id"
        ]
    );
    assert_eq!(audited[0]["definition_sha256"], echo["definition_sha256"]);
    finish(&h, &[&key_id, &plain_id]).await;
}
