//! What stands between a caller and a hostile or changing upstream: a changed definition loses
//! its approval (rug pull), answers that repeat the credential, carry error text or non-text
//! content are not passed on, guardrails check arguments and results (their hits count even when
//! redacted arguments are refused), and an endpoint the egress rules refuse is never dialed.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use super::*;

/// Every text of the answer, as one string, to look for leaks in.
fn text(v: &Value) -> String {
    v.to_string()
}

fn assert_tool_error(v: &Value, code: &str) {
    assert_eq!(v["result"]["isError"], true, "{v}");
    assert_eq!(v["result"]["structuredContent"]["error"]["code"], code, "{v}");
}

/// A guardrail policy on the harness app only, so other suites on the database are untouched.
async fn policy(h: &Harness, id: &str, stage: &str, action: &str, hit_limit: Option<Value>) {
    sqlx::query(
        "INSERT INTO guardrail_policies (id, display_name, app_id, stage, action, rules, hit_limit)
         VALUES ($1, $1, $2, $3, $4, '[{\"kind\":\"pii\",\"kinds\":[\"email\"]}]', $5)
         ON CONFLICT (id) DO UPDATE SET stage = EXCLUDED.stage, action = EXCLUDED.action,
                                        hit_limit = EXCLUDED.hit_limit",
    )
    .bind(id)
    .bind(&h.app_id)
    .bind(stage)
    .bind(action)
    .bind(hit_limit)
    .execute(&h.db)
    .await
    .expect("guardrail policy");
}

#[tokio::test]
async fn mcp_upstream_changed_definition_and_hostile_answers_are_contained() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-r", tag(&h));
    register(&h, &id, format!("http://{addr}/rugpull")).await;
    assert_eq!(sync(&h, &id).await.0, StatusCode::OK);
    for name in ["echo", "leak", "fail", "image"] {
        ready(&h, &id, name).await;
    }
    let (key_id, token) = h.create_key("guards", &["mcp.call"]).await;
    let echo = format!("upstream__{id}__echo");
    let approved = tool(&h, &id, "echo").await["definition_sha256"].clone();
    let v = call(&h, &token, &echo, json!({ "text": "one" })).await;
    assert_eq!(v["result"]["content"][0]["text"], "one", "{v}");

    // The upstream now lists a wider `echo`: the sync pins it and clears its approval.
    let (s, v) = sync(&h, &id).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let counts = json!({ "added": 0, "changed": 1, "removed": 0, "unapproved": 1 });
    assert_eq!(v["sync"], counts);
    let now = tool(&h, &id, "echo").await;
    assert_eq!(
        (&now["approved"], &now["drifted"]),
        (&json!(false), &json!(true)),
        "{now}"
    );
    assert_eq!(now["approved_sha256"], approved);
    assert_unknown(&call(&h, &token, &echo, json!({ "text": "two" })).await);
    let stale = json!({ "approved": true, "expected_sha256": approved });
    assert_eq!(set_approval(&h, &id, "echo", stale).await.0, StatusCode::CONFLICT);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action = 'mcp_upstream.tools_sync' AND target_id = $1",
    )
    .bind(&id)
    .fetch_one(&h.db)
    .await
    .expect("sql");
    assert_eq!(audited, 2);

    // A credential echo, an upstream error and an image are refused with fixed words only.
    for (name, code) in [
        ("leak", "upstream_failed"),
        ("fail", "upstream_failed"),
        ("image", "unsupported_content"),
    ] {
        let v = call(&h, &token, &format!("upstream__{id}__{name}"), json!({})).await;
        assert_tool_error(&v, code);
        for leak in [SECRET_VALUE, fixture::MARKER] {
            assert!(!text(&v).contains(leak), "{name}: {v}");
        }
    }
    assert!(rec.all().iter().filter(|s| s.method == "tools/call").count() >= 4);

    // A tool the upstream stops listing is marked removed, unapproved, and cannot be approved. The
    // endpoint moves in SQL so the approvals stand until sync itself finds the tools gone (a PATCH
    // would already clear them: see `mcp_upstream_new_endpoint_clears_every_tool_approval`).
    sqlx::query("UPDATE mcp_upstreams SET endpoint_url = $2 WHERE id = $1")
        .bind(&id)
        .bind(format!("http://{addr}/pages"))
        .execute(&h.db)
        .await
        .expect("sql");
    let (_, v) = sync(&h, &id).await;
    // Six tools disappear; the three still approved at this point lose their approval.
    assert_eq!(
        (&v["sync"]["removed"], &v["sync"]["unapproved"]),
        (&json!(6), &json!(3)),
        "{v}"
    );
    let gone = tool(&h, &id, "leak").await;
    assert_eq!(
        (&gone["removed_upstream"], &gone["approved"]),
        (&json!(true), &json!(false))
    );
    let again = json!({ "approved": true, "expected_sha256": gone["definition_sha256"] });
    let (s, _) = set_approval(&h, &id, "leak", again).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    finish(&h, &[&key_id]).await;
}

#[tokio::test]
async fn mcp_upstream_guardrails_check_arguments_and_results_and_lock_out() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-g", tag(&h));
    register(&h, &id, format!("http://{addr}/tools")).await;
    assert_eq!(sync(&h, &id).await.0, StatusCode::OK);
    ready(&h, &id, "echo").await;
    ready(&h, &id, "pii").await;
    let (key_id, token) = h.create_key("guardrails", &["mcp.call"]).await;
    let (echo, pii) = (format!("upstream__{id}__echo"), format!("upstream__{id}__pii"));
    let (inp, out) = (format!("in-{}", tag(&h)), format!("out-{}", tag(&h)));

    // Redacted arguments are what the upstream receives; redacted results are what the caller gets.
    policy(&h, &inp, "input", "redact", None).await;
    policy(&h, &out, "output", "redact", None).await;
    let v = call(&h, &token, &echo, json!({ "text": "mail bob@example.com" })).await;
    assert!(!text(&v).contains("bob@example.com"), "{v}");
    let sent = rec
        .all()
        .into_iter()
        .rfind(|s| s.method == "tools/call")
        .expect("sent");
    let arg = sent.params["arguments"]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        arg.starts_with("mail ") && !arg.contains("bob@example.com"),
        "{arg}"
    );
    let v = call(&h, &token, &pii, json!({})).await;
    let shown = v["result"]["content"][0]["text"].as_str().unwrap_or_default();
    assert!(shown.starts_with("Reach ") && !shown.contains("alice@"), "{v}");

    // A blocked result is not passed on.
    policy(&h, &out, "output", "block", None).await;
    let v = call(&h, &token, &pii, json!({})).await;
    assert_tool_error(&v, "content_filter");
    assert!(!text(&v).contains("alice@"), "{v}");

    // Blocked arguments are never sent, and repeated hits lock the caller out. The redaction
    // above is this policy's first hit, so the third hit locks.
    let limit = json!({ "max_hits": 3, "window_minutes": 10, "lock_minutes": 10 });
    policy(&h, &inp, "input", "block", Some(limit)).await;
    let before = rec.total();
    for _ in 0..2 {
        let v = call(&h, &token, &echo, json!({ "text": "x@example.com" })).await;
        assert_tool_error(&v, "validation_failed");
    }
    let v = call(&h, &token, &echo, json!({ "text": "clean" })).await;
    assert_eq!(v["error"]["code"], -32002, "locked: {v}");
    assert_eq!(
        rec.total(),
        before,
        "nothing blocked or locked reached the upstream"
    );
    let locks = "UPDATE guardrail_locks SET cleared_at = now() WHERE app_id = $1";
    sqlx::query(locks)
        .bind(&h.app_id)
        .execute(&h.db)
        .await
        .expect("sql");
    sqlx::query("DELETE FROM guardrail_policies WHERE app_id = $1")
        .bind(&h.app_id)
        .execute(&h.db)
        .await
        .expect("sql");
    finish(&h, &[&key_id]).await;
}

/// Redaction that makes the arguments too long for the pinned schema refuses the call, and its
/// hits still count toward the lock.
#[tokio::test]
async fn mcp_upstream_hits_count_when_redacted_arguments_no_longer_fit() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-k", tag(&h));
    register(&h, &id, format!("http://{addr}/tools")).await;
    assert_eq!(sync(&h, &id).await.0, StatusCode::OK);
    ready(&h, &id, "echo").await;
    let (key_id, token) = h.create_key("refit", &["mcp.call"]).await;
    let echo = format!("upstream__{id}__echo");
    let inp = format!("fit-{}", tag(&h));
    let limit = json!({ "max_hits": 2, "window_minutes": 10, "lock_minutes": 10 });
    policy(&h, &inp, "input", "redact", Some(limit)).await;
    // 64 characters, the schema's most; `[REDACTED:EMAIL]` is one longer than the address.
    let text = format!("{} bob@example.com", "x".repeat(48));
    assert_eq!(text.chars().count(), 64);
    for _ in 0..2 {
        let v = call(&h, &token, &echo, json!({ "text": text })).await;
        assert_tool_error(&v, "validation_failed");
    }
    let hits: i64 = sqlx::query_scalar("SELECT count(*) FROM guardrail_hits WHERE policy_id = $1")
        .bind(&inp)
        .fetch_one(&h.db)
        .await
        .expect("sql");
    assert_eq!(hits, 2, "both refused calls kept their hits");
    let v = call(&h, &token, &echo, json!({ "text": "clean" })).await;
    assert_eq!(v["error"]["code"], -32002, "locked: {v}");
    assert_eq!(rec.total(), 4, "only the sync reached the upstream");
    let locks = "UPDATE guardrail_locks SET cleared_at = now() WHERE app_id = $1";
    sqlx::query(locks)
        .bind(&h.app_id)
        .execute(&h.db)
        .await
        .expect("sql");
    sqlx::query("DELETE FROM guardrail_policies WHERE app_id = $1")
        .bind(&h.app_id)
        .execute(&h.db)
        .await
        .expect("sql");
    finish(&h, &[&key_id]).await;
}

/// An endpoint the egress rules now refuse (written past the API) is never dialed, even for an
/// approved and granted tool.
#[tokio::test]
async fn mcp_upstream_endpoint_the_egress_rules_refuse_is_never_dialed() {
    let h = mcp_support::setup().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let count = Arc::new(AtomicUsize::new(0));
    let accepted = count.clone();
    tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            accepted.fetch_add(1, Ordering::SeqCst);
        }
    });
    let id = format!("up-{}-s", tag(&h));
    register(&h, &id, format!("http://{addr}/mcp")).await;
    let by_name = format!("https://localhost:{}/mcp", addr.port());
    sqlx::query("UPDATE mcp_upstreams SET endpoint_url = $2, allow_private_network = false WHERE id = $1;")
        .bind(&id)
        .bind(&by_name)
        .execute(&h.db)
        .await
        .expect("sql");
    sqlx::query(
        "INSERT INTO mcp_upstream_tools (upstream_id, tool_name, input_schema, definition_sha256, approved, approved_sha256)
         VALUES ($1, 'echo', '{\"type\":\"object\"}', 'h', true, 'h')",
    )
    .bind(&id)
    .execute(&h.db)
    .await
    .expect("sql");
    let user = h.user_id.to_string();
    for (kind, target) in [("app", h.app_id.as_str()), ("user", user.as_str())] {
        assert_eq!(
            grant(&h, Method::POST, &id, kind, target, "echo").await.0,
            StatusCode::CREATED
        );
    }
    let (key_id, token) = h.create_key("egress", &["mcp.call"]).await;
    let v = call(&h, &token, &format!("upstream__{id}__echo"), json!({})).await;
    assert_tool_error(&v, "upstream_failed");
    assert!(!text(&v).contains(SECRET_VALUE), "{v}");
    assert_eq!(count.load(Ordering::SeqCst), 0, "a refused endpoint was dialed");
    finish(&h, &[&key_id]).await;
}
