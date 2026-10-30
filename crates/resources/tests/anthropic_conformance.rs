#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Anthropic Messages adapter against the protocol fixture, through the paid routes: wire shape
//! (key header, `anthropic-version`, top-level `system`, `max_tokens`), usage from
//! `message_start` and `message_delta`, and charge evidence. Generate only.

mod common;

use axum::http::StatusCode;
use common::{
    Env, conformance,
    connections::{VendorRecorder, vendor_server},
    env, unique,
};
use serde_json::{Value, json};
use std::sync::Arc;

async fn ready() -> Env {
    let e = env(|l| {
        l.model_timeout_secs = 2;
        l.request_timeout_secs = 10;
    })
    .await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    e
}

fn model() -> Value {
    json!({
        "generate": { "model": "claude-fixture" },
        "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 },
    })
}

fn connection(e: &Env, origin: &str) -> Value {
    let key = e.secret_value(&unique("anthropic-key"), "anthropic-test-key");
    json!({ "id": unique("an-"), "display_name": "Anthropic", "protocol": "anthropic", "preset": "anthropic",
            "base_url": origin, "auth": { "kind": "api_key_header", "secret": key },
            "allow_private_network": true })
}

/// A resource on a fresh fixture: its id, the fixture's recorder and the connection id.
async fn resource(e: &Env) -> (String, Arc<VendorRecorder>, Value) {
    let (origin, rec) = vendor_server().await;
    let conn = connection(e, &origin);
    let id = conn["id"].clone();
    (e.connected_model(conn, model()).await, rec, id)
}

#[tokio::test]
async fn streams_with_system_prompt_and_settles_with_provider_usage() {
    let e = ready().await;
    let (res, rec, conn) = resource(&e).await;
    let body = json!({ "system": "be brief", "max_tokens": 16, "messages": [
        { "role": "user", "content": "hi" },
        { "role": "assistant", "content": "hello" },
        { "role": "user", "content": "tell me" },
    ] });
    let (s, events, id) = e.generate_body(&res, body).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(conformance::text(&events), "Fixture answer: tell me ");
    let usage = conformance::settled(&e, &events, id).await;
    // "be brief" is not a message; "hihellotell me" = 14 chars -> 4 tokens in; 4 words out.
    assert_eq!(
        (usage["input_tokens"].as_i64(), usage["output_tokens"].as_i64()),
        (Some(4), Some(4)),
        "{usage}"
    );

    let seen = rec.all();
    let req = &seen[0];
    assert_eq!(req.path, "/v1/messages");
    assert_eq!(req.header("x-api-key"), Some("anthropic-test-key"));
    assert_eq!(req.header("authorization"), None);
    assert_eq!(req.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(req.body["system"], "be brief", "system is top-level");
    let roles: Vec<&str> = req.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
    assert_eq!(req.body["max_tokens"], 16);
    assert_eq!(
        (&req.body["stream"], &req.body["model"]),
        (&json!(true), &json!("claude-fixture"))
    );

    // No embeddings API: the connection refuses a resource that declares model.embed.
    let mut cfg = model();
    cfg["connection"] = conn;
    cfg["embed"] = json!({ "model": "x", "version": "1", "dimensions": 8 });
    let body = json!({ "id": unique("res"), "kind": "model", "display_name": "x", "config": cfg });
    let (s, v) = e.call("POST", "/api/v1/admin/resources", &[], body).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
}

#[tokio::test]
async fn failures_after_sending_are_unresolved_and_refusals_release() {
    let e = ready().await;
    let (res, rec, _) = resource(&e).await;
    let cases = [
        ("[[status-400]] x", "provider_error"),
        ("[[status-429]] x", "provider_error"),
        ("[[status-500]] x", "provider_error"),
        ("one two three [[fail-mid]]", "provider_error"),
        ("[[finish-error]] x", "provider_error"),
        ("[[oversize]] x", "provider_error"),
        ("[[no-usage]] x", "no_usage"),
    ];
    conformance::unresolved(&e, &res, &cases, &|| rec.total()).await;
    conformance::refused_releases(&e, connection(&e, "http://127.0.0.1:1"), model(), false).await;
}

#[tokio::test]
async fn thinking_goes_out_top_level_when_the_resource_enables_it() {
    let e = env(|l| {
        l.model_timeout_secs = 2;
        l.request_timeout_secs = 10;
        l.model_max_output_tokens = 4096;
    })
    .await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    let (origin, rec) = vendor_server().await;
    let mut cfg = model();
    cfg["generate"]["provider_options"] = json!(["thinking"]);
    let res = e.connected_model(connection(&e, &origin), cfg).await;
    let thinking = json!({ "type": "enabled", "budget_tokens": 1024 });
    let body = json!({ "max_tokens": 2048, "messages": [{ "role": "user", "content": "hi" }],
                       "provider_options": { "anthropic": { "thinking": thinking } } });
    let (s, events, _) = e.generate_body(&res, body).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(events.last().map(|(n, _)| n.as_str()), Some("done"), "{events:?}");
    assert_eq!(rec.all()[0].body["thinking"], thinking);
}
