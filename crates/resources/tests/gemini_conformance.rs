#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Gemini adapter (Gemini API and Vertex AI presets) against the protocol fixture, through the
//! paid routes: URL shapes, auth, `systemInstruction`, roles, `maxOutputTokens`, a stream with
//! no end marker, embeddings per preset, and charge evidence.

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
        "generate": { "model": "gemini-fixture" },
        "embed": { "model": "gemini-embed", "version": "1", "dimensions": 16 },
        "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 },
    })
}

fn gemini_api(e: &Env, origin: &str) -> Value {
    let key = e.secret_value(&unique("gemini-key"), "gemini-test-key");
    json!({ "id": unique("gm-"), "display_name": "Gemini", "protocol": "gemini", "preset": "gemini_api",
            "base_url": format!("{origin}/v1beta"), "auth": { "kind": "api_key_header", "secret": key },
            "allow_private_network": true })
}

fn vertex(e: &Env, origin: &str) -> Value {
    let token = e.secret_value(&unique("vertex-token"), "vertex-test-token");
    json!({ "id": unique("vx-"), "display_name": "Vertex", "protocol": "gemini", "preset": "vertex_ai",
            "base_url": format!("{origin}/v1/projects/test-project/locations/us-central1"),
            "auth": { "kind": "bearer", "secret": token }, "allow_private_network": true })
}

#[tokio::test]
async fn both_presets_stream_embed_and_settle_with_provider_usage() {
    let e = ready().await;
    let body = json!({ "system": "be brief", "max_tokens": 16, "messages": [
        { "role": "user", "content": "hi" },
        { "role": "assistant", "content": "hello" },
        { "role": "user", "content": "tell me" },
    ] });
    for vertex_preset in [false, true] {
        let (origin, rec) = vendor_server().await;
        let conn = if vertex_preset {
            vertex(&e, &origin)
        } else {
            gemini_api(&e, &origin)
        };
        let res = e.connected_model(conn, model()).await;
        let (s, events, id) = e.generate_body(&res, body.clone()).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(conformance::text(&events), "Fixture answer: tell me ");
        let usage = conformance::settled(&e, &events, id).await;
        // "hihellotell me" = 14 chars -> 4 tokens in; 4 words out.
        assert_eq!(
            (usage["input_tokens"].as_i64(), usage["output_tokens"].as_i64()),
            (Some(4), Some(4)),
            "{usage}"
        );
        let (s, v) = e.embed(&res, &["one", "two three four five"]).await;
        assert_eq!(
            (s, v["usage"]["state"].as_str()),
            (StatusCode::OK, Some("settled")),
            "{v}"
        );
        assert_eq!(v["embeddings"][1].as_array().unwrap().len(), 16);
        // 1 + 5 tokens, summed across Vertex's per-input requests.
        assert_eq!(v["usage"]["input_tokens"], 6, "{v}");

        let seen = rec.all();
        let chat = &seen[0];
        assert_eq!(chat.query.as_deref(), Some("alt=sse"));
        assert_eq!(chat.body["systemInstruction"]["parts"][0]["text"], "be brief");
        let roles: Vec<&str> = chat.body["contents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "model", "user"]);
        assert_eq!(chat.body["generationConfig"]["maxOutputTokens"], 16);
        assert!(chat.body.get("model").is_none(), "the model is in the URL");
        if vertex_preset {
            let base = "/v1/projects/test-project/locations/us-central1/publishers/google/models";
            assert_eq!(chat.path, format!("{base}/gemini-fixture:streamGenerateContent"));
            assert_eq!(chat.header("authorization"), Some("Bearer vertex-test-token"));
            assert_eq!(seen.len(), 3, "one :predict request per input");
            for p in &seen[1..] {
                assert_eq!(p.path, format!("{base}/gemini-embed:predict"));
                assert_eq!(p.body["parameters"]["outputDimensionality"], 16);
                assert_eq!(p.body["instances"].as_array().unwrap().len(), 1);
                assert_eq!(p.body["instances"][0]["task_type"], "RETRIEVAL_DOCUMENT");
            }
        } else {
            assert_eq!(chat.path, "/v1beta/models/gemini-fixture:streamGenerateContent");
            assert_eq!(chat.header("x-goog-api-key"), Some("gemini-test-key"));
            assert_eq!(chat.header("authorization"), None);
            let embed = &seen[1];
            assert_eq!(embed.path, "/v1beta/models/gemini-embed:batchEmbedContents");
            let r = &embed.body["requests"][0];
            assert_eq!(r["model"], "models/gemini-embed");
            assert_eq!(r["embedContentConfig"]["outputDimensionality"], 16);
            assert_eq!(r["embedContentConfig"]["taskType"], "RETRIEVAL_DOCUMENT");
        }
        // A query embed asks for the query task type.
        let (s, v) = e
            .embed_body(&res, json!({ "inputs": ["q"], "purpose": "query" }))
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let last = rec.all().pop().unwrap();
        let task = if vertex_preset {
            &last.body["instances"][0]["task_type"]
        } else {
            &last.body["requests"][0]["embedContentConfig"]["taskType"]
        };
        assert_eq!(task, "RETRIEVAL_QUERY");
    }
}

#[tokio::test]
async fn failures_after_sending_are_unresolved_and_refusals_release() {
    let e = ready().await;
    let (origin, rec) = vendor_server().await;
    let res = e.connected_model(gemini_api(&e, &origin), model()).await;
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

    // Vertex embeds one input per request: a failure after the first was sent is unresolved,
    // never released, because the first input was charged.
    let (origin, rec) = vendor_server().await;
    let res = e.connected_model(vertex(&e, &origin), model()).await;
    let (s, v) = e.embed(&res, &["fine", "[[fail]]"]).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("upstream_failed"))
    );
    assert_eq!(e.wait_terminal(e.only_op(&res).await).await.0, "unresolved");
    assert_eq!(rec.total(), 2);

    conformance::refused_releases(&e, gemini_api(&e, "http://127.0.0.1:1"), model(), true).await;
    conformance::refused_releases(&e, vertex(&e, "http://127.0.0.1:1"), model(), true).await;
}

#[tokio::test]
async fn thinking_config_goes_into_generation_config_when_enabled() {
    let e = ready().await;
    let (origin, rec) = vendor_server().await;
    let mut cfg = model();
    cfg["generate"]["provider_options"] = json!(["thinkingConfig"]);
    let res = e.connected_model(gemini_api(&e, &origin), cfg).await;
    let body = json!({ "max_tokens": 16, "messages": [{ "role": "user", "content": "hi" }],
                       "provider_options": { "gemini": { "thinkingConfig": { "thinkingLevel": "HIGH" } } } });
    let (s, events, _) = e.generate_body(&res, body).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(events.last().map(|(n, _)| n.as_str()), Some("done"), "{events:?}");
    let done = &events.last().unwrap().1;
    assert_eq!(done["native"]["finish_reason"], "STOP", "{done}");
    assert_eq!(
        rec.all()[0].body["generationConfig"]["thinkingConfig"],
        json!({ "thinkingLevel": "HIGH" })
    );
}
