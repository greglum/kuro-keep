//! The one fallback from a modern `tools/call`: only a `400` JSON version refusal to that very
//! request, naming `2026-07-28` and listing a legacy revision, leads to `initialize`. Any other
//! answer may mean the tool ran, so nothing more is sent. Access that ends while the modern call
//! is out stops the call before the handshake.

use std::{sync::Arc, time::Duration};

use super::{
    handshake::{MODERN, assert_changed, seen, tool_calls},
    *,
};

const PATH: &str = "/dual-call";

/// A `/dual-call` upstream with an approved, granted `echo`, a stored `2026-07-28` hint, and a
/// key that may call it. Returns the fixture, the key id and token, and the tool name.
async fn modern_hinted(h: &Harness, suffix: &str) -> (Arc<fixture::Recorder>, String, String, String) {
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-{suffix}", tag(h));
    register(h, &id, format!("http://{addr}{PATH}")).await;
    assert_eq!(sync(h, &id).await.0, StatusCode::OK);
    ready(h, &id, "echo").await;
    sqlx::query("UPDATE mcp_upstreams SET negotiated_protocol_version = $2 WHERE id = $1")
        .bind(&id)
        .bind(MODERN)
        .execute(&h.db)
        .await
        .expect("sql");
    let (key_id, token) = h.create_key(suffix, &["mcp.call"]).await;
    (rec, key_id, token, format!("upstream__{id}__echo"))
}

/// What the fixture saw of the legacy handshake on [`PATH`].
fn handshakes(rec: &fixture::Recorder) -> (usize, usize) {
    (
        seen(rec, PATH, "initialize"),
        seen(rec, PATH, "notifications/initialized"),
    )
}

#[tokio::test]
async fn mcp_upstream_modern_call_falls_back_only_on_its_own_version_refusal() {
    let h = mcp_support::setup().await;
    let (rec, key_id, token, name) = modern_hinted(&h, "r").await;
    let before = handshakes(&rec);

    // A result at `400`, a refusal with a `null` id, one naming another version, one at `200`,
    // one with a repeated `id`, a well-formed refusal sent as an event stream or with two content
    // types, and one whose `supported` lists a number: each is sent once and fails, with no
    // handshake.
    let ambiguous = [
        "result-400",
        "stray",
        "misnamed",
        "ok-200",
        "repeated-id",
        "stream-refusal",
        "joined-type",
        "two-types",
        "odd-supported",
    ];
    for (n, text) in ambiguous.into_iter().enumerate() {
        let v = call(&h, &token, &name, json!({ "text": text })).await;
        let error = &v["result"]["structuredContent"]["error"];
        assert_eq!(error["code"], "upstream_failed", "{text}: {v}");
        assert_eq!(tool_calls(&rec, PATH).len(), n + 1, "{text}");
        assert_eq!(handshakes(&rec), before, "{text}");
    }

    // A refusal to this request that names `2026-07-28` and lists a legacy revision: one
    // `initialize`, then the call once more in the legacy form.
    fixture::release(&rec);
    let v = call(&h, &token, &name, json!({ "text": "held-ok" })).await;
    assert_eq!(v["result"]["content"][0]["text"], "held-ok", "{v}");
    let sent = tool_calls(&rec, PATH);
    assert_eq!(sent.len(), 11, "{sent:?}");
    assert_eq!(sent[9].protocol.as_deref(), Some(MODERN));
    assert_eq!(
        sent[10].params,
        json!({ "name": "echo", "arguments": { "text": "held-ok" } })
    );
    assert_eq!(
        (
            sent[10].mcp_method.as_deref(),
            sent[10].mcp_name.as_deref(),
            sent[10].session.is_some()
        ),
        (None, None, true)
    );
    assert_eq!(handshakes(&rec), (before.0 + 1, before.1 + 1));
    finish(&h, &[&key_id]).await;
}

/// Wait until [`PATH`] has seen more than `before` requests of `method`, make `change`, and let
/// the held answer go.
async fn when_held<F: std::future::Future<Output = ()>>(
    rec: &fixture::Recorder,
    method: &str,
    before: usize,
    change: F,
) {
    for _ in 0..500 {
        if seen(rec, PATH, method) > before {
            change.await;
            fixture::release(rec);
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no {method} reached the upstream");
}

#[tokio::test]
async fn mcp_upstream_access_ended_during_a_modern_call_sends_no_handshake() {
    let h = mcp_support::setup().await;
    let (rec, key_id, token, name) = modern_hinted(&h, "d").await;
    let principal = "UPDATE principals SET disabled_at = CASE WHEN $2 THEN now() END WHERE id = $1";

    // The key's principal is disabled while the modern call is out.
    let before = (tool_calls(&rec, PATH).len(), handshakes(&rec));
    let disable = async {
        let off = sqlx::query(principal).bind(h.user_id).bind(true);
        off.execute(&h.db).await.expect("sql");
    };
    let (v, ()) = tokio::join!(
        call(&h, &token, &name, json!({ "text": "held-1" })),
        when_held(&rec, "tools/call", before.0, disable)
    );
    assert_changed(&v);
    assert_eq!(
        (tool_calls(&rec, PATH).len(), handshakes(&rec)),
        (before.0 + 1, before.1)
    );
    sqlx::query(principal)
        .bind(h.user_id)
        .bind(false)
        .execute(&h.db)
        .await
        .expect("sql");

    // The key is revoked while the modern call is out.
    let before = (tool_calls(&rec, PATH).len(), handshakes(&rec));
    let revoke = async {
        let path = format!("/api/v1/admin/api-keys/{key_id}/revoke");
        let (s, v) = h.admin(Method::POST, &path, Some(json!({}))).await;
        assert!(s.is_success(), "{v}");
    };
    let (v, ()) = tokio::join!(
        call(&h, &token, &name, json!({ "text": "held-2" })),
        when_held(&rec, "tools/call", before.0, revoke)
    );
    assert_changed(&v);
    assert_eq!(
        (tool_calls(&rec, PATH).len(), handshakes(&rec)),
        (before.0 + 1, before.1)
    );
    finish(&h, &[]).await;
}

#[tokio::test]
async fn mcp_upstream_access_ended_during_a_fallback_initialize_sends_nothing_more() {
    let h = mcp_support::setup().await;
    let (rec, key_id, token, name) = modern_hinted(&h, "i").await;

    // The key is revoked while the fallback `initialize` waits for its answer.
    let before = (tool_calls(&rec, PATH).len(), handshakes(&rec));
    let revoke = async {
        let path = format!("/api/v1/admin/api-keys/{key_id}/revoke");
        let (s, v) = h.admin(Method::POST, &path, Some(json!({}))).await;
        assert!(s.is_success(), "{v}");
    };
    let (v, ()) = tokio::join!(
        call(&h, &token, &name, json!({ "text": "init-hold" })),
        when_held(&rec, "initialize", before.1.0, revoke)
    );
    assert_changed(&v);
    assert_eq!(
        (tool_calls(&rec, PATH).len(), handshakes(&rec)),
        (before.0 + 1, (before.1.0 + 1, before.1.1))
    );
    finish(&h, &[]).await;
}
