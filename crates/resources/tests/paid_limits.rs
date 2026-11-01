#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! The most a paid call can hold or spend: the bound an unresolved call holds, with or without
//! reported usage, and the deployment's monthly model ceiling. No test here reaches a provider;
//! the inline fixture answers.

mod common;

use axum::http::StatusCode;
use common::{Env, env, key, unique};
use serde_json::{Value, json};

async fn model_env(tune: impl FnOnce(&mut kernel::config::Limits)) -> (Env, String) {
    let e = env(tune).await;
    let res = unique("gen");
    // Pricing: 1 micro-dollar per input token, 2 per output token.
    e.create_resource(&res, "model", e.model_config(16)).await;
    e.grant(&res, "model.generate").await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    (e, res)
}

async fn generate(e: &Env, res: &str, prompt: &str, max_tokens: u32) -> (StatusCode, Value) {
    let body = json!({ "messages": [{ "role": "user", "content": prompt }], "max_tokens": max_tokens });
    let path = format!("/_mw/api/v1/models/{res}/generate");
    e.call("POST", &path, &[("idempotency-key", &key())], body).await
}

/// A call that ends unresolved with no reported usage holds the most it could bill: the input's
/// bytes (byte-level BPE never yields more tokens) plus overheads and the output cap, not the
/// estimate, which counts a run of four letters as one token.
#[tokio::test]
async fn unresolved_without_usage_holds_the_byte_bound() {
    let (e, res) = model_env(|_| {}).await;
    let prompt = format!("{} [[no-usage]]", "x".repeat(400 - " [[no-usage]]".len()));
    let (s, v) = generate(&e, &res, &prompt, 16).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let row: (String, Option<String>, i64, Option<i64>) = sqlx::query_as(
        "SELECT state, unresolved_reason, est_tokens, est_cost_micros FROM paid_operations
          WHERE resource_id = $1",
    )
    .bind(&res)
    .fetch_one(e.db())
    .await
    .unwrap();
    // 400 bytes, 4 for the message and 3 for the reply; 16 output tokens at 2 micro-dollars each.
    let input = 400 + 4 + 3;
    assert_eq!(
        row,
        (
            "unresolved".into(),
            Some("no_usage".into()),
            input + 16,
            Some(input + 16 * 2)
        )
    );
}

/// A stream cut after partial usage keeps both request bounds: neither a smaller input report
/// nor a smaller output report proves the final bill.
#[tokio::test]
async fn cut_after_usage_keeps_the_input_bound_and_output_cap() {
    let (e, res) = model_env(|_| {}).await;
    // The fixture reports one input token per character and a few output tokens, then fails.
    let prompt = format!(
        "{} [[usage-then-fail]]",
        "x".repeat(400 - " [[usage-then-fail]]".len())
    );
    let (s, v) = generate(&e, &res, &prompt, 64).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let row: (String, Option<String>, i64, Option<i64>) = sqlx::query_as(
        "SELECT state, unresolved_reason, est_tokens, est_cost_micros FROM paid_operations
          WHERE resource_id = $1",
    )
    .bind(&res)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "unresolved".into(),
            Some("provider_error".into()),
            407 + 64,
            Some(407 + 64 * 2)
        )
    );
}

/// The deployment's monthly model ceiling refuses a call the app's own allowance would admit.
/// One micro-dollar is below any priced call, whatever other tests have spent, so this holds
/// with other tests running against the same database.
#[tokio::test]
async fn the_deployment_ceiling_refuses_before_reserving() {
    let (e, res) = model_env(|l| l.model_monthly_cost_micros = Some(1)).await;
    let (s, v) = generate(&e, &res, "hello world", 8).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("allowance_exhausted")),
        "{v}"
    );
    let reserved: i64 = sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE resource_id = $1")
        .bind(&res)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!((reserved, e.rec.total()), (0, 0), "nothing reserved or sent");
}
