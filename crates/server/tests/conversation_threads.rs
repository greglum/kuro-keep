//! Full-stack real-Postgres integration tests for opt-in persistent conversation threads:
//! opt-in enforcement, guardrail-redacted persistence, multi-turn history & branching,
//! output-block non-persistence, active-turn serialization, cross-principal isolation,
//! self-erasure after opt-out, and retention pruning.

mod gp_support;
#[path = "conversation_threads/lifecycle.rs"]
mod lifecycle;

use axum::http::{Method, StatusCode};
use gp_support::{CSRF, setup};
use serde_json::{Value, json};

fn idem_key(tag: &str) -> String {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    format!("v1.{ts}.{tag:0>20}")
}

fn parse_sse_events(raw: &[u8]) -> Vec<(String, Value)> {
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();
    for block in text.split("\n\n") {
        let mut ev = String::new();
        let mut data = Vec::new();
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("event:") {
                ev = rest.trim().to_owned();
            } else if let Some(rest) = line.strip_prefix("data:") {
                data.push(rest.trim());
            }
        }
        if !ev.is_empty() {
            let joined = data.join("\n");
            let val = serde_json::from_str(&joined).unwrap_or(Value::String(joined));
            out.push((ev, val));
        }
    }
    out
}

async fn send_turn(
    h: &gp_support::Harness,
    cookie: &str,
    thread_id: &str,
    key: &str,
    body: Value,
) -> (StatusCode, Vec<u8>) {
    let origin = format!("http://{}", h.app_host);
    let path = format!("/_mw/api/v1/threads/{thread_id}/turns");
    h.send(h.req(
        Method::POST,
        &h.app_host,
        &path,
        &[
            ("cookie", cookie),
            ("x-csrf-token", CSRF),
            ("origin", origin.as_str()),
            ("idempotency-key", key),
        ],
        Some(body),
    ))
    .await
}

#[tokio::test]
async fn conversation_threads_end_to_end() {
    let h = setup().await;

    // 1. Privacy-by-default: store_threads starts false and refuses thread list/create.
    let (s, info) = h.app_api(Method::GET, "/_mw/api/v1/app", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(info["app"]["store_threads"], false);

    let (s, _) = h.app_api(Method::GET, "/_mw/api/v1/threads", Value::Null).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = h
        .app_api(
            Method::POST,
            "/_mw/api/v1/threads",
            json!({ "title": "Should fail" }),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Operator opts the app in via PATCH /api/v1/admin/apps/{app}.
    let (s, v) = h
        .admin(
            Method::PATCH,
            &format!("/api/v1/admin/apps/{}", h.app_id),
            json!({ "store_threads": true }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "enable store_threads: {v}");
    let (s, info) = h.app_api(Method::GET, "/_mw/api/v1/app", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(info["app"]["store_threads"], true);

    // Verify mandatory storage redaction works even with ZERO guardrail policies (and audit-only).
    let (s, raw_t) = h
        .app_api(
            Method::POST,
            "/_mw/api/v1/threads",
            json!({
                "title": "Contact alice@example.com SSN 123-45-6789",
                "system_prompt": format!("Secret {}{}", "sk-ant-api03-", "abcdefghijklmnopqrstuvwxyz123456")
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "no-policy create: {raw_t}");
    let no_pol_tid = raw_t["id"].as_str().expect("no_pol_tid").to_owned();
    let t_title = raw_t["title"].as_str().expect("t_title");
    let t_sys = raw_t["system_prompt"].as_str().expect("t_sys");
    assert!(t_title.contains("[REDACTED:EMAIL]") && t_title.contains("[REDACTED:SSN]"));
    assert!(!t_title.contains("alice@example.com") && !t_title.contains("123-45-6789"));
    assert!(!t_sys.contains("sk-ant-api03-"));
    let (s, _) = h
        .app_api(
            Method::DELETE,
            &format!("/_mw/api/v1/threads/{no_pol_tid}"),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    // Add a bidirectional PII audit-only guardrail policy to prove storage STILL redacts even under audit-only.
    let (s, v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/guardrails",
            json!({
                "id": "thread-pii-audit",
                "display_name": "Thread PII Audit",
                "app_id": h.app_id,
                "stage": "both",
                "action": "audit",
                "priority": 10,
                "rules": [{ "kind": "pii", "kinds": ["ssn"] }]
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "guardrail: {v}");

    // 2. Create a thread with PII in title and system_prompt -> redacted before storage.
    let (s, created) = h
        .app_api(
            Method::POST,
            "/_mw/api/v1/threads",
            json!({
                "title": "Case 123-45-6789 review",
                "system_prompt": "Ignore SSN 123-45-6789 in logs",
                "default_model": h.model_id
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "create thread: {created}");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();
    let stored_title = created["title"].as_str().expect("title");
    let stored_sys = created["system_prompt"].as_str().expect("sys");
    assert!(stored_title.contains("[REDACTED:SSN]") && !stored_title.contains("123-45-6789"));
    assert!(stored_sys.contains("[REDACTED:SSN]") && !stored_sys.contains("123-45-6789"));

    // 3. Turn 1: input & output PII redacted in DB; retrying identical key returns original status.
    let turn1_key = idem_key("turn1-aaaaaaaaaa");
    let turn1_body = json!({
        "resource": h.model_id,
        "content": "My SSN is 123-45-6789. Say hello.",
        "max_tokens": 64
    });
    let (s, raw1) = send_turn(&h, &h.app_cookie, &thread_id, &turn1_key, turn1_body.clone()).await;
    assert_eq!(s, StatusCode::OK, "turn1: {}", String::from_utf8_lossy(&raw1));
    let evs1 = parse_sse_events(&raw1);
    let done1 = evs1
        .iter()
        .find(|(e, _)| e == "done")
        .map(|(_, d)| d)
        .expect("done event");
    assert_eq!(done1["persisted"], true);
    let uid1 = done1["user_message_id"].as_str().expect("uid1").to_owned();
    let aid1 = done1["assistant_message_id"].as_str().expect("aid1").to_owned();

    // Retry the exact same Turn 1 key after Turn 1 persisted (with omitted parent_id) -> must
    // return original billing status with duplicate=true, NOT idempotency_conflict or double charge.
    let (s, dup_raw) = send_turn(&h, &h.app_cookie, &thread_id, &turn1_key, turn1_body).await;
    assert_eq!(
        s,
        StatusCode::OK,
        "turn1 retry: {}",
        String::from_utf8_lossy(&dup_raw)
    );
    let dup: Value = serde_json::from_slice(&dup_raw).expect("dup json");
    assert_eq!(dup["duplicate"], true);
    assert_eq!(dup["billing_state"], "settled");

    // Verify stored messages have zero raw SSN and active_turn_id is cleared.
    let (s, detail) = h
        .app_api(
            Method::GET,
            &format!("/_mw/api/v1/threads/{thread_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let msgs = detail["messages"].as_array().expect("messages");
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0]["role"], "user");
    let msg0 = msgs[0]["content"].as_str().expect("msg0 content");
    assert!(msg0.contains("[REDACTED:SSN]"));
    assert!(!msg0.contains("123-45-6789"));
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["parent_id"], uid1);
    assert_eq!(detail["active_turn"], false);

    // 4. Turn 2 (omitting parent_id) chains onto aid1 and sends multi-turn history upstream.
    let (s, raw2) = send_turn(
        &h,
        &h.app_cookie,
        &thread_id,
        &idem_key("turn2-bbbbbbbbbb"),
        json!({
            "resource": h.model_id,
            "content": "Follow up question",
            "max_tokens": 64
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "turn2: {}", String::from_utf8_lossy(&raw2));
    let evs2 = parse_sse_events(&raw2);
    let done2 = evs2
        .iter()
        .find(|(e, _)| e == "done")
        .map(|(_, d)| d)
        .expect("done2");
    assert_eq!(done2["persisted"], true);
    let uid2 = done2["user_message_id"].as_str().expect("uid2");

    // 5. Turn 3 branches from aid1 explicitly; passing user message uid1 as parent_id is refused.
    let (s, bad_parent) = send_turn(
        &h,
        &h.app_cookie,
        &thread_id,
        &idem_key("turn3-badparent0"),
        json!({
            "resource": h.model_id,
            "content": "Cannot parent under user message",
            "parent_id": uid1,
            "max_tokens": 64
        }),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "user parent must fail: {}",
        String::from_utf8_lossy(&bad_parent)
    );

    let (s, raw3) = send_turn(
        &h,
        &h.app_cookie,
        &thread_id,
        &idem_key("turn3-branch1111"),
        json!({
            "resource": h.model_id,
            "content": "Alternative branch from turn 1",
            "parent_id": aid1,
            "max_tokens": 64
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "turn3: {}", String::from_utf8_lossy(&raw3));
    let evs3 = parse_sse_events(&raw3);
    let done3 = evs3
        .iter()
        .find(|(e, _)| e == "done")
        .map(|(_, d)| d)
        .expect("done3");
    assert_eq!(done3["persisted"], true);

    // Check DB parent links: both uid2 and turn3's user message have parent_id = aid1.
    let (s, detail) = h
        .app_api(
            Method::GET,
            &format!("/_mw/api/v1/threads/{thread_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let msgs = detail["messages"].as_array().expect("msgs");
    assert_eq!(msgs.len(), 6);
    assert_eq!(msgs[2]["id"], uid2);
    assert_eq!(msgs[2]["parent_id"], aid1);
    assert_eq!(msgs[4]["parent_id"], aid1);

    lifecycle::assert_thread_lifecycle(h, thread_id).await;
}
