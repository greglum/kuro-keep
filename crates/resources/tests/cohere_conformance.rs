#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Cohere v2 adapter against the protocol fixture, through the paid routes: bearer auth, the
//! system message, `max_tokens`, billed usage from `message-end`, embed fields, and charge
//! evidence.

mod common;

use axum::http::StatusCode;
use common::{Env, conformance, connections::vendor_server, env, unique};
use serde_json::{Value, json};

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
        "generate": { "model": "command-fixture" },
        "embed": { "model": "embed-v4.0", "version": "1", "dimensions": 16 },
        "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 },
    })
}

fn connection(e: &Env, origin: &str) -> Value {
    let key = e.secret_value(&unique("cohere-key"), "cohere-test-key");
    json!({ "id": unique("co-"), "display_name": "Cohere", "protocol": "cohere", "preset": "cohere",
            "base_url": origin, "auth": { "kind": "bearer", "secret": key }, "allow_private_network": true })
}

#[tokio::test]
async fn streams_embeds_and_settles_with_billed_usage() {
    let e = ready().await;
    let (origin, rec) = vendor_server().await;
    let res = e.connected_model(connection(&e, &origin), model()).await;
    let body = json!({ "system": "be brief", "max_tokens": 16, "messages": [
        { "role": "user", "content": "tell me" },
    ] });
    let (s, events, id) = e.generate_body(&res, body).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(conformance::text(&events), "Fixture answer: tell me ");
    let usage = conformance::settled(&e, &events, id).await;
    // Billed units, not `tokens`: the fixture's "be brieftell me" = 15 chars -> 4 billed tokens in.
    assert_eq!(
        (usage["input_tokens"].as_i64(), usage["output_tokens"].as_i64()),
        (Some(4), Some(4)),
        "{usage}"
    );
    let (s, v) = e.embed(&res, &["one", "two"]).await;
    assert_eq!(
        (s, v["usage"]["state"].as_str()),
        (StatusCode::OK, Some("settled")),
        "{v}"
    );
    assert_eq!(v["embeddings"][0].as_array().unwrap().len(), 16);

    let seen = rec.all();
    let chat = &seen[0];
    assert_eq!(chat.path, "/v2/chat");
    assert_eq!(chat.header("authorization"), Some("Bearer cohere-test-key"));
    assert_eq!(
        chat.body["messages"][0],
        json!({ "role": "system", "content": "be brief" })
    );
    assert_eq!(chat.body["messages"][1]["role"], "user");
    assert_eq!(
        (&chat.body["max_tokens"], &chat.body["stream"]),
        (&json!(16), &json!(true))
    );
    let embed = &seen[1];
    assert_eq!(embed.path, "/v2/embed");
    assert_eq!(embed.body["input_type"], "search_document");
    assert_eq!(embed.body["embedding_types"], json!(["float"]));
    assert_eq!(embed.body["output_dimension"], 16);
    assert_eq!(embed.body["texts"], json!(["one", "two"]));
    let (s, v) = e
        .embed_body(&res, json!({ "inputs": ["q"], "purpose": "query" }))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(rec.all()[2].body["input_type"], "search_query");
    let (s, _) = e
        .embed_body(&res, json!({ "inputs": ["q"], "purpose": "summary" }))
        .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "an unknown purpose is refused"
    );
}

#[tokio::test]
async fn failures_after_sending_are_unresolved_and_refusals_release() {
    let e = ready().await;
    let (origin, rec) = vendor_server().await;
    let res = e.connected_model(connection(&e, &origin), model()).await;
    let cases = [
        ("[[status-400]] x", "provider_error"),
        ("[[status-429]] x", "provider_error"),
        ("[[status-500]] x", "provider_error"),
        // Cohere's mid-stream error shape is unverified; the fixture stops before message-end.
        ("one two three [[fail-mid]]", "stream_ended"),
        ("[[finish-error]] x", "provider_error"),
        ("[[oversize]] x", "provider_error"),
        ("[[no-usage]] x", "no_usage"),
    ];
    conformance::unresolved(&e, &res, &cases, &|| rec.total()).await;
    let (s, _) = e.embed(&res, &["[[fail]]"]).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert_eq!(e.wait_terminal(e.only_op(&res).await).await.0, "unresolved");

    conformance::refused_releases(&e, connection(&e, "http://127.0.0.1:1"), model(), true).await;
}
