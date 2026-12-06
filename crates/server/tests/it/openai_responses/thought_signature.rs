//! Gemini thought signatures survive `/v1/responses` output, storage, continuation, and echo.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    http::{StatusCode, header},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::gp_support::{Harness, setup};
use crate::responses_support::{add_model, ap, bad, count_resp, ok, post_sse, set_store, tools_payload, txt};

const MODEL: &str = "gem-signed";
pub(super) const SIG: &str = "Co8CAdHtim9opaque+/signature==";

pub(super) type Seen = Arc<Mutex<Vec<Value>>>;

/// Capturing Gemini mock: a signed and an unsigned call until tool results arrive, then text.
/// A `SIG:<value>` prompt picks the signature.
pub(super) async fn setup_gemini(h: &Harness, model: &str) -> Seen {
    let seen: Seen = Arc::default();
    let sc = seen.clone();
    let app = Router::new().fallback(move |Json(b): Json<Value>| {
        let sc = sc.clone();
        async move {
            let prompt = b["contents"][0]["parts"][0]["text"].as_str().unwrap_or("");
            let sig = prompt.strip_prefix("SIG:").unwrap_or(SIG).to_owned();
            let parts = if b.to_string().contains("functionResponse") {
                json!([{ "text": "54F cloudy" }])
            } else {
                json!([
                    { "functionCall": { "id": "call_a", "name": "get_weather", "args": { "city": "SEA" } }, "thoughtSignature": sig },
                    { "functionCall": { "id": "call_b", "name": "get_weather", "args": { "city": "PDX" } } },
                ])
            };
            sc.lock().expect("lock").push(b);
            let chunk = json!({
                "candidates": [{ "content": { "role": "model", "parts": parts }, "finishReason": "STOP", "index": 0 }],
                "usageMetadata": { "promptTokenCount": 5, "candidatesTokenCount": 5, "totalTokenCount": 10 }
            });
            let sse = format!("data: {chunk}\r\n\r\n");
            (StatusCode::OK, [(header::CONTENT_TYPE, "text/event-stream")], sse)
        }
    });
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = l.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    let secret = h
        .kernel
        .config
        .connection_secrets_dir
        .join(format!("{model}-key"));
    std::fs::write(&secret, "test-secret-key").expect("write secret");
    let conn = json!({ "id": model, "display_name": model, "protocol": "gemini", "preset": "gemini_api", "base_url": format!("http://{addr}/v1beta"), "auth": { "kind": "api_key_header", "secret": format!("file:{}", secret.display()) }, "allow_private_network": true });
    ap(h, "/api/v1/admin/connections", conn).await;
    add_model(h, model, json!({ "connection": model })).await;
    seen
}

pub(super) fn request(model: &str, input: Value, previous: Option<&Value>) -> Value {
    json!({ "model": model, "input": input, "tools": tools_payload(), "max_output_tokens": 32, "previous_response_id": previous })
}

pub(super) fn results() -> Vec<Value> {
    ["call_a", "call_b"]
        .into_iter()
        .map(|id| json!({ "type": "function_call_output", "call_id": id, "output": "54F cloudy" }))
        .collect()
}

/// The latest provider request carries the signature on the matching call and only there.
pub(super) fn assert_provider_saw_signature(seen: &Seen, ctx: &str) {
    let body = seen.lock().expect("lock").last().expect("request").clone();
    let calls: Vec<Value> = body["contents"]
        .as_array()
        .expect("contents")
        .iter()
        .flat_map(|c| c["parts"].as_array().cloned().unwrap_or_default())
        .filter(|p| p.get("functionCall").is_some())
        .collect();
    assert_eq!(calls.len(), 2, "{ctx}: {body}");
    assert_eq!(calls[0]["functionCall"]["args"]["city"], "SEA", "{ctx}");
    assert_eq!(calls[0]["thoughtSignature"], SIG, "{ctx}: {body}");
    assert!(calls[1].get("thoughtSignature").is_none(), "{ctx}: {body}");
}

#[tokio::test]
async fn gemini_thought_signature_survives_chaining_and_client_echo() {
    let h = setup().await;
    set_store(&h, true).await;
    let seen = setup_gemini(&h, MODEL).await;

    // previous_response_id continuation, JSON then SSE.
    let mut output = Value::Null;
    for stream in [false, true] {
        let mut first = request(MODEL, json!("Weather?"), None);
        first["stream"] = json!(stream);
        let resp = if stream {
            let evs = post_sse(&h, first).await;
            let done: Vec<&Value> = evs
                .iter()
                .filter(|(n, _)| n == "response.output_item.done")
                .map(|(_, v)| &v["item"])
                .collect();
            let (last, body) = evs.last().expect("last");
            assert_eq!(last, "response.completed", "{body}");
            let resp = body["response"].clone();
            assert_eq!(json!(done), resp["output"]);
            resp
        } else {
            ok(&h, first).await
        };
        ok(&h, request(MODEL, json!(results()), Some(&resp["id"]))).await;
        assert_provider_saw_signature(&seen, &format!("stream={stream}"));

        output = resp["output"].clone();
        assert_eq!(
            output[0]["extra_content"],
            json!({ "google": { "thought_signature": SIG } })
        );
        let mut unsigned: Vec<&str> = output[1]
            .as_object()
            .expect("item")
            .keys()
            .map(String::as_str)
            .collect();
        unsigned.sort_unstable();
        assert_eq!(unsigned, ["arguments", "call_id", "id", "name", "status", "type"]);
    }

    // Client-echoed items reach the provider, and again after a later hop replays stored input.
    let mut echo = vec![json!({ "type": "message", "role": "user", "content": "Weather?" })];
    echo.extend(output.as_array().expect("output").clone());
    echo.extend(results());
    let echoed = ok(&h, request(MODEL, json!(echo), None)).await;
    assert_provider_saw_signature(&seen, "echo");
    let next = ok(&h, request(MODEL, json!("More?"), Some(&echoed["id"]))).await;
    assert_eq!(txt(&next), "54F cloudy");
    assert_provider_saw_signature(&seen, "stored echo");

    // Same limits as Chat Completions; mandatory storage redaction still covers the field.
    let secret_like = format!("{}{}", "sk-", "abcdefghijklmnopqrstuvwxyz");
    let before = count_resp(&h).await;
    for (sig, code, dispatched) in [
        (json!("has space"), "validation_failed", 0),
        (json!("x".repeat(16_385)), "validation_failed", 0),
        (json!(7), "validation_failed", 0),
        (json!(secret_like), "content_filter", 1),
    ] {
        let mut input = echo.clone();
        input[1]["extra_content"]["google"]["thought_signature"] = sig;
        let sent = seen.lock().expect("lock").len();
        let err = bad(&h, request(MODEL, json!(input), None), StatusCode::BAD_REQUEST).await;
        assert_eq!(err["error"]["code"], code, "{err}");
        assert_eq!(seen.lock().expect("lock").len() - sent, dispatched, "{err}");
    }
    assert_eq!(count_resp(&h).await, before);
}
