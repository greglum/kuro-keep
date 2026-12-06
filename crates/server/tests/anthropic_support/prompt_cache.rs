//! Prompt-cache breakpoints through `POST /v1/messages`: `cache_control` reaches the Anthropic
//! upstream on the same blocks, and the provider's cache-read and cache-write counts settle at
//! their configured rates. A resource without a cache-write rate gets no breakpoints.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{admin_post, cached_usage_model_priced, post_msg, unix_secs, x_msg};
use crate::gp_support::{json_of, setup};

#[tokio::test]
async fn cache_control_reaches_the_upstream_and_cache_tokens_bill_at_their_rates() {
    let h = setup().await;
    let tag = h.app_id.strip_prefix("gpapp-").unwrap_or("x");
    let model = format!("anth-cache-{tag}");
    let pricing = json!({
        "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000,
        "cache_read_micros_per_mtok": 100_000, "cache_write_micros_per_mtok": 1_250_000,
    });
    let seen = cached_usage_model_priced(&h, &model, pricing).await;
    let mark = json!({ "type": "ephemeral" });
    let body = json!({
        "model": model, "max_tokens": 64,
        "tools": [{ "name": "search", "input_schema": { "type": "object" }, "cache_control": mark }],
        "system": [
            { "type": "text", "text": "You are a coding agent.", "cache_control": mark },
            { "type": "text", "text": "Today is Friday." },
        ],
        "messages": [{ "role": "user", "content": [
            { "type": "text", "text": "Read the repo.", "cache_control": mark },
        ] }],
    });
    let (s, _, b) = x_msg(&h, body.clone()).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));

    let sent: Value = seen.lock().expect("seen")[0].clone();
    assert_eq!(sent["tools"][0]["cache_control"], mark, "{sent}");
    assert_eq!(sent["system"][0]["cache_control"], mark, "{sent}");
    assert_eq!(sent["system"][1].get("cache_control"), None, "{sent}");
    assert_eq!(sent["messages"][0]["content"][0]["cache_control"], mark, "{sent}");

    let usage = &json_of(&b)["usage"];
    assert_eq!(usage["cache_creation_input_tokens"], 200, "{usage}");
    assert_eq!(usage["cache_read_input_tokens"], 500, "{usage}");
    // 100 uncached at $1, 200 written at $1.25, 500 read at $0.10 (per million), 50 out at $2:
    // 100 + 250 + 50 + 100 micros.
    let (state, input, cost): (String, Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT state, input_tokens, cost_micros FROM paid_operations WHERE resource_id = $1")
            .bind(&model)
            .fetch_one(&h.db)
            .await
            .expect("ledger");
    assert_eq!((state.as_str(), input, cost), ("settled", Some(800), Some(500)));

    // Without a cache-write rate, cache writes would bill at the input rate, so the same body
    // reaches the upstream with no breakpoint, as before breakpoints were forwarded.
    let plain = format!("anth-nocache-{tag}");
    let pricing = json!({ "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 });
    let seen = cached_usage_model_priced(&h, &plain, pricing).await;
    let mut body = body;
    body["model"] = json!(plain);
    let (s, _, b) = x_msg(&h, body).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let sent: Value = seen.lock().expect("seen")[0].clone();
    assert!(!sent.to_string().contains("cache_control"), "{sent}");
    assert_eq!(
        sent["system"], "You are a coding agent.\nToday is Friday.",
        "{sent}"
    );
}

/// Priced and unpriced targets receive the same system text, joined as before breakpoints
/// existed, and guardrails scan that exact text: a policy that needs the single newline between
/// two system blocks blocks the request whether or not a block is marked.
#[tokio::test]
async fn guardrails_scan_the_system_text_every_target_receives() {
    let h = setup().await;
    let tag = h.app_id.strip_prefix("gpapp-").unwrap_or("x");
    admin_post(
        &h,
        "/api/v1/admin/guardrails",
        json!({
            "id": format!("anth-nl-block-{tag}"), "display_name": "Newline Block", "app_id": h.app_id,
            "stage": "input", "action": "block", "priority": 10,
            "rules": [{ "kind": "regex", "name": "nl", "pattern": "alpha\\nbeta" }],
        }),
    )
    .await;
    let priced = json!({
        "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000,
        "cache_read_micros_per_mtok": 100_000, "cache_write_micros_per_mtok": 1_250_000,
    });
    let unpriced = json!({ "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 });
    for (name, pricing) in [("unpriced", unpriced), ("priced", priced)] {
        let model = format!("anth-nl-{name}-{tag}");
        let seen = cached_usage_model_priced(&h, &model, pricing).await;
        for mark in [json!({ "type": "ephemeral" }), Value::Null] {
            let body = json!({
                "model": model, "max_tokens": 16,
                "system": [
                    { "type": "text", "text": "alpha", "cache_control": mark },
                    { "type": "text", "text": "beta" },
                ],
                "messages": [{ "role": "user", "content": "hi" }],
            });
            let (s, _, b) = x_msg(&h, body).await;
            assert_eq!(
                s,
                StatusCode::BAD_REQUEST,
                "{name} {mark}: {}",
                String::from_utf8_lossy(&b)
            );
        }
        assert!(
            seen.lock().expect("seen").is_empty(),
            "{name}: nothing reaches the upstream"
        );
    }
}

/// Breakpoints are not part of the Idempotency-Key hash: a retry that adds or drops them replays
/// the first response instead of failing with a conflict, as it did before they were forwarded.
#[tokio::test]
async fn breakpoints_do_not_change_the_idempotency_hash() {
    let h = setup().await;
    let tag = h.app_id.strip_prefix("gpapp-").unwrap_or("x");
    let model = format!("anth-idem-{tag}");
    let pricing = json!({
        "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000,
        "cache_read_micros_per_mtok": 100_000, "cache_write_micros_per_mtok": 1_250_000,
    });
    let seen = cached_usage_model_priced(&h, &model, pricing).await;
    let body = |mark: Value| {
        json!({
            "model": model, "max_tokens": 16,
            "system": [
                { "type": "text", "text": "You are a coding agent.", "cache_control": mark },
                { "type": "text", "text": "Today is Friday." },
            ],
            "messages": [{ "role": "user", "content": [
                { "type": "text", "text": "Read the repo.", "cache_control": mark },
            ] }],
        })
    };
    let idem = format!("v1.{}.anthcachemarks01", unix_secs());
    let headers = [
        ("x-api-key", h.token.as_str()),
        ("idempotency-key", idem.as_str()),
    ];
    let (s, _, b) = post_msg(&h, &headers, body(Value::Null)).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let (s, _, b) = post_msg(&h, &headers, body(json!({ "type": "ephemeral" }))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(json_of(&b)["duplicate"], true, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        seen.lock().expect("seen").len(),
        1,
        "the retry is not sent upstream"
    );
}
