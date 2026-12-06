//! What a call checks around its exchange with the upstream: a new endpoint clears every tool
//! approval, access that ends while the upstream answers `initialize` stops the call before
//! `tools/call` is sent, and each attempt is audited before anything is sent. A `2026-07-28`
//! revision hint sends one modern request with no handshake, and falls back once only when the
//! upstream says it is legacy.

use std::time::Duration;

use super::*;

fn assert_changed(v: &Value) {
    let error = &v["result"]["structuredContent"]["error"];
    assert_eq!(error["code"], "upstream_failed", "{v}");
    assert_eq!(
        error["message"], "The upstream tool call failed (changed).",
        "{v}"
    );
}

/// Calls of `path` the fixture has seen with `method`.
fn seen(rec: &fixture::Recorder, path: &str, method: &str) -> usize {
    rec.all()
        .iter()
        .filter(|s| s.path == path && s.method == method)
        .count()
}

#[tokio::test]
async fn mcp_upstream_new_endpoint_clears_every_tool_approval() {
    let h = mcp_support::setup().await;
    let (old, _) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let (new, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-e", tag(&h));
    register(&h, &id, format!("http://{old}/tools")).await;
    assert_eq!(sync(&h, &id).await.0, StatusCode::OK);
    ready(&h, &id, "echo").await;
    let (key_id, token) = h.create_key("endpoint", &["mcp.call"]).await;
    let name = format!("upstream__{id}__echo");
    let hi = json!({ "text": "hi" });
    assert_eq!(
        call(&h, &token, &name, hi.clone()).await["result"]["isError"],
        false
    );
    let old_tool = tool(&h, &id, "echo").await;
    let hash = &old_tool["definition_sha256"];
    let stale = json!({
        "approved": true, "expected_sha256": hash,
        "expected_upstream_updated_at": old_tool["upstream_updated_at"]
    });

    // The same definitions behind another endpoint: approvals do not carry over.
    let moved = json!({ "endpoint_url": format!("http://{new}/tools") });
    let (s, v) = h.admin(Method::PATCH, &format!("{BASE}/{id}"), Some(moved)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let now = tool(&h, &id, "echo").await;
    assert_eq!(
        (
            &now["approved"],
            &now["approved_sha256"],
            &now["approved_by"],
            &now["drifted"]
        ),
        (&json!(false), &Value::Null, &Value::Null, &json!(false)),
        "{now}"
    );
    let detail: Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE action = 'mcp_upstream.update' AND target_id = $1",
    )
    .bind(&id)
    .fetch_one(&h.db)
    .await
    .expect("sql");
    assert_eq!(detail["unapproved"], 1, "{detail}");
    assert!(listed(&h, &token).await.is_empty());
    assert_unknown(&call(&h, &token, &name, hi.clone()).await);
    // The stored definition came from the old endpoint, so it cannot be approved before a sync.
    assert_eq!(now["removed_upstream"], true, "{now}");
    let (s, v) = set_approval(&h, &id, "echo", stale.clone()).await;
    assert_eq!(
        (s, &v["error"]["field"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &json!("/approved")),
        "{v}"
    );
    // A sync alone does not approve again, though the hash is the same.
    let (s, v) = sync(&h, &id).await;
    assert_eq!((s, &v["sync"]["changed"]), (StatusCode::OK, &json!(0)), "{v}");
    assert_eq!(&tool(&h, &id, "echo").await["definition_sha256"], hash);
    let (s, v) = set_approval(&h, &id, "echo", stale).await;
    assert_eq!(
        (s, &v["error"]["field"]),
        (StatusCode::CONFLICT, &json!("/expected_upstream_updated_at")),
        "{v}"
    );
    assert_unknown(&call(&h, &token, &name, hi.clone()).await);
    assert_eq!(seen(&rec, "/tools", "tools/call"), 0);
    approve(&h, &id, "echo").await;
    assert_eq!(call(&h, &token, &name, hi).await["result"]["isError"], false);
    assert_eq!(seen(&rec, "/tools", "tools/call"), 1);
    // A patch that sends the same endpoint keeps the approval.
    let same = json!({ "endpoint_url": format!("http://{new}/tools"), "display_name": "Same" });
    assert_eq!(
        h.admin(Method::PATCH, &format!("{BASE}/{id}"), Some(same))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(tool(&h, &id, "echo").await["approved"], true);
    finish(&h, &[&key_id]).await;
}

/// Wait until `/hold` has seen more than `before` handshakes, then make `change`.
async fn when_held<F: std::future::Future<Output = ()>>(rec: &fixture::Recorder, before: usize, change: F) {
    for _ in 0..500 {
        if seen(rec, "/hold", "initialize") > before {
            change.await;
            fixture::release(rec);
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the call never reached initialize");
}

#[tokio::test]
async fn mcp_upstream_access_ended_during_initialize_stops_the_call() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-w", tag(&h));
    register(&h, &id, format!("http://{addr}/hold")).await;
    fixture::release(&rec);
    assert_eq!(sync(&h, &id).await.0, StatusCode::OK);
    ready(&h, &id, "echo").await;
    let (key_id, token) = h.create_key("held", &["mcp.call"]).await;
    let name = format!("upstream__{id}__echo");
    let args = json!({ "text": "held-arg-7f3" });
    let user = h.user_id.to_string();
    let upstream = format!("{BASE}/{id}");

    // The user grant is removed while the upstream is in its handshake.
    let before = seen(&rec, "/hold", "initialize");
    let revoke = async {
        let (s, _) = grant(&h, Method::DELETE, &id, "user", &user, "echo").await;
        assert_eq!(s, StatusCode::OK);
    };
    let (v, ()) = tokio::join!(
        call(&h, &token, &name, args.clone()),
        when_held(&rec, before, revoke)
    );
    assert_changed(&v);
    assert_eq!(
        grant(&h, Method::POST, &id, "user", &user, "echo").await.0,
        StatusCode::CREATED
    );

    // The upstream is turned off while it is in its handshake.
    let before = seen(&rec, "/hold", "initialize");
    let off = async {
        let off = json!({ "enabled": false });
        assert_eq!(
            h.admin(Method::PATCH, &upstream, Some(off)).await.0,
            StatusCode::OK
        );
    };
    let (v, ()) = tokio::join!(
        call(&h, &token, &name, args.clone()),
        when_held(&rec, before, off)
    );
    assert_changed(&v);
    let on = json!({ "enabled": true });
    assert_eq!(
        h.admin(Method::PATCH, &upstream, Some(on)).await.0,
        StatusCode::OK
    );

    // Nothing changes: the call goes through.
    fixture::release(&rec);
    let v = call(&h, &token, &name, args.clone()).await;
    assert_eq!(v["result"]["content"][0]["text"], "held-arg-7f3", "{v}");

    // The key is revoked while the upstream is in its handshake.
    let before = seen(&rec, "/hold", "initialize");
    let revoke_key = async {
        let path = format!("/api/v1/admin/api-keys/{key_id}/revoke");
        let (s, v) = h.admin(Method::POST, &path, Some(json!({}))).await;
        assert!(s.is_success(), "{v}");
    };
    let (v, ()) = tokio::join!(
        call(&h, &token, &name, args.clone()),
        when_held(&rec, before, revoke_key)
    );
    assert_changed(&v);
    assert_eq!(
        seen(&rec, "/hold", "tools/call"),
        1,
        "only the unchanged call was sent"
    );

    // Every attempt was audited before anything was sent, with metadata only.
    let attempts: Vec<Value> = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE action = 'mcp_upstream.call_attempt' AND target_id = $1
          ORDER BY id",
    )
    .bind(format!("{id}/echo"))
    .fetch_all(&h.db)
    .await
    .expect("sql");
    assert_eq!(attempts.len(), 4, "{attempts:?}");
    let keys: Vec<&String> = attempts[0].as_object().expect("detail object").keys().collect();
    assert_eq!(
        keys,
        [
            "api_key_id",
            "app_id",
            "definition_sha256",
            "tool_name",
            "upstream_id"
        ]
    );
    assert_eq!(attempts[0]["api_key_id"], key_id.as_str());
    assert!(attempts.iter().all(|a| !a.to_string().contains("held-arg")));
    let outcomes: Vec<String> = sqlx::query_scalar(
        "SELECT detail->>'outcome' FROM audit_events WHERE action = 'mcp_upstream_tool.call' AND target_id = $1
          ORDER BY id",
    )
    .bind(format!("{id}/echo"))
    .fetch_all(&h.db)
    .await
    .expect("sql");
    assert_eq!(
        outcomes,
        ["upstream_failed", "upstream_failed", "ok", "upstream_failed"]
    );
    finish(&h, &[]).await;
}

/// A call the upstream fails keeps its attempt on record beside the failed outcome.
#[tokio::test]
async fn mcp_upstream_failed_call_keeps_its_attempt() {
    let h = mcp_support::setup().await;
    let (addr, _) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-f", tag(&h));
    register(&h, &id, format!("http://{addr}/tools")).await;
    assert_eq!(sync(&h, &id).await.0, StatusCode::OK);
    ready(&h, &id, "fail").await;
    let (key_id, token) = h.create_key("attempt", &["mcp.call"]).await;
    let v = call(&h, &token, &format!("upstream__{id}__fail"), json!({})).await;
    assert_eq!(v["result"]["isError"], true, "{v}");
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT action, outcome FROM audit_events WHERE target_id = $1 ORDER BY id")
            .bind(format!("{id}/fail"))
            .fetch_all(&h.db)
            .await
            .expect("sql");
    let actions: Vec<(&str, &str)> = rows.iter().map(|(a, o)| (a.as_str(), o.as_str())).collect();
    assert_eq!(
        actions[actions.len() - 2..],
        [
            ("mcp_upstream.call_attempt", "success"),
            ("mcp_upstream_tool.call", "refused")
        ]
    );
    finish(&h, &[&key_id]).await;
}

const MODERN: &str = "2026-07-28";

/// The tool calls `path` has seen, in order.
fn tool_calls(rec: &fixture::Recorder, path: &str) -> Vec<fixture::Seen> {
    rec.all()
        .into_iter()
        .filter(|s| s.path == path && s.method == "tools/call")
        .collect()
}

#[tokio::test]
async fn mcp_upstream_modern_call_sends_no_handshake_and_no_retry() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-m", tag(&h));
    register(&h, &id, format!("http://{addr}/modern-tools")).await;
    let (s, v) = sync(&h, &id).await;
    assert_eq!(
        (s, &v["protocol_version"]),
        (StatusCode::OK, &json!(MODERN)),
        "{v}"
    );
    ready(&h, &id, "echo").await;
    ready(&h, &id, "fail").await;
    let (key_id, token) = h.create_key("modern", &["mcp.call"]).await;

    let v = call(
        &h,
        &token,
        &format!("upstream__{id}__echo"),
        json!({ "text": "hi" }),
    )
    .await;
    assert_eq!(v["result"]["content"][0]["text"], "hi", "{v}");
    assert_eq!(v["result"]["isError"], false, "{v}");
    let sent = tool_calls(&rec, "/modern-tools");
    assert_eq!(sent.len(), 1, "{sent:?}");
    let sent = &sent[0];
    assert_eq!(
        (
            sent.protocol.as_deref(),
            sent.mcp_method.as_deref(),
            sent.mcp_name.as_deref()
        ),
        (Some(MODERN), Some("tools/call"), Some("echo"))
    );
    assert_eq!(sent.session, None);
    assert_eq!(sent.authorization, Some(format!("Bearer {SECRET_VALUE}")));
    let meta = &sent.params["_meta"];
    assert_eq!(meta["io.modelcontextprotocol/protocolVersion"], MODERN, "{meta}");
    assert_eq!(
        meta["io.modelcontextprotocol/clientCapabilities"],
        json!({}),
        "{meta}"
    );
    assert_eq!(
        (&sent.params["name"], &sent.params["arguments"]),
        (&json!("echo"), &json!({ "text": "hi" }))
    );

    // A JSON-RPC error to a modern call, even `-32602`, may come from a tool that ran: not retried.
    let v = call(&h, &token, &format!("upstream__{id}__fail"), json!({})).await;
    let error = &v["result"]["structuredContent"]["error"];
    assert_eq!(
        error["message"], "The upstream tool call failed (rpc_error).",
        "{v}"
    );
    assert_eq!(tool_calls(&rec, "/modern-tools").len(), 2);
    assert_eq!(seen(&rec, "/modern-tools", "initialize"), 0);
    finish(&h, &[&key_id]).await;
}

#[tokio::test]
async fn mcp_upstream_refused_modern_call_falls_back_once() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-l", tag(&h));
    register(&h, &id, format!("http://{addr}/tools")).await;
    assert_eq!(sync(&h, &id).await.0, StatusCode::OK);
    ready(&h, &id, "echo").await;
    let (key_id, token) = h.create_key("fallback", &["mcp.call"]).await;
    let name = format!("upstream__{id}__echo");

    // A legacy hint: today's exchange, with no modern header or `_meta`.
    let v = call(&h, &token, &name, json!({ "text": "hi" })).await;
    assert_eq!(v["result"]["content"][0]["text"], "hi", "{v}");
    let legacy = tool_calls(&rec, "/tools");
    assert_eq!(legacy.len(), 1, "{legacy:?}");
    assert_eq!(
        (legacy[0].mcp_method.as_deref(), legacy[0].mcp_name.as_deref()),
        (None, None)
    );
    assert_eq!(
        legacy[0].params,
        json!({ "name": "echo", "arguments": { "text": "hi" } })
    );

    // A stale modern hint: the legacy upstream answers the modern call `400` with a body that is
    // not a modern error, so the call is sent once more after `initialize`.
    let hint = "UPDATE mcp_upstreams SET negotiated_protocol_version = $2 WHERE id = $1";
    sqlx::query(hint)
        .bind(&id)
        .bind(MODERN)
        .execute(&h.db)
        .await
        .expect("sql");
    let before = seen(&rec, "/tools", "initialize");
    let v = call(&h, &token, &name, json!({ "text": "again" })).await;
    assert_eq!(v["result"]["content"][0]["text"], "again", "{v}");
    let sent = tool_calls(&rec, "/tools");
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert_eq!(
        (
            sent[1].protocol.as_deref(),
            sent[1].mcp_name.as_deref(),
            &sent[1].session
        ),
        (Some(MODERN), Some("echo"), &None)
    );
    assert_eq!(
        sent[2].params,
        json!({ "name": "echo", "arguments": { "text": "again" } })
    );
    assert!(sent[2].session.is_some());
    assert_eq!(seen(&rec, "/tools", "initialize"), before + 1);
    // The proxy never writes the hint; only a sync does.
    let stored: Option<String> =
        sqlx::query_scalar("SELECT negotiated_protocol_version FROM mcp_upstreams WHERE id = $1")
            .bind(&id)
            .fetch_one(&h.db)
            .await
            .expect("sql");
    assert_eq!(stored.as_deref(), Some(MODERN));
    finish(&h, &[&key_id]).await;
}
