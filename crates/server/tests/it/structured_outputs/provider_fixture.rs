use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    routing::post,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;

use crate::gp_support::Harness;

/// Spawn a mock OpenAI SSE server capturing each incoming request body and returning configurable
/// structured content and cache/reasoning usage breakdowns based on prompt markers.
pub(super) async fn spawn_capturing_openai_mock() -> (String, Arc<Mutex<Vec<Value>>>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = seen.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_c = seen_c.clone();
            async move {
                let prompt = body["messages"][0]["content"].as_str().unwrap_or("").to_owned();
                seen_c.lock().expect("lock").push(body);
                let (content, usage) = if prompt.contains("ZERO_DETAILS") {
                    (
                        r#"{"answer":"ok"}"#,
                        json!({"prompt_tokens": 20, "completion_tokens": 10, "prompt_tokens_details": {"cached_tokens": 0}, "completion_tokens_details": {"reasoning_tokens": 0}}),
                    )
                } else if prompt.contains("OVERSHOOT_DETAILS") {
                    (
                        r#"{"answer":"ok"}"#,
                        json!({"prompt_tokens": 100, "completion_tokens": 40, "prompt_tokens_details": {"cached_tokens": 500}, "completion_tokens_details": {"reasoning_tokens": 200}}),
                    )
                } else if prompt.contains("ESCAPED_PII") {
                    (
                        r#"{"answer":"SSN \u003123-45-6789"}"#,
                        json!({"prompt_tokens": 50, "completion_tokens": 20}),
                    )
                } else if prompt.contains("ENUM_PII") {
                    (
                        r#"{"status":"123-45-6789"}"#,
                        json!({"prompt_tokens": 50, "completion_tokens": 20}),
                    )
                } else {
                    (
                        r#"{"answer":"ok"}"#,
                        json!({"prompt_tokens": 200, "completion_tokens": 80, "prompt_tokens_details": {"cached_tokens": 120}, "completion_tokens_details": {"reasoning_tokens": 30}}),
                    )
                };
                let c1 = json!({"id":"cmpl-so","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":content},"finish_reason":null}]});
                let c2 = json!({"id":"cmpl-so","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":usage});
                let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    sse,
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), seen)
}

pub(super) async fn setup_model(h: &Harness, conn_id: &str, preset: &str, base_url: &str, model_id: &str) {
    let auth = if matches!(preset, "vllm" | "ollama") {
        json!({ "kind": "none" })
    } else {
        let path = h
            .kernel
            .config
            .connection_secrets_dir
            .join(format!("{conn_id}-key"));
        std::fs::write(&path, "test-secret-key").expect("write secret");
        json!({ "kind": "api_key_header", "secret": format!("file:{}", path.display()) })
    };
    let (cs, cv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/connections",
            json!({
                "id": conn_id,
                "display_name": conn_id,
                "protocol": if preset == "anthropic" { "anthropic" } else if preset == "gemini" { "gemini" } else { "openai_compatible" },
                "preset": if preset == "gemini" { "gemini_api" } else { preset },
                "base_url": base_url,
                "auth": auth,
                "allow_private_network": true,
            }),
        )
        .await;
    assert!(cs.is_success(), "{cs}: {cv}");

    let (rs, rv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            json!({
                "id": model_id,
                "kind": "model",
                "display_name": model_id,
                "config": {
                    "connection": conn_id,
                    "generate": { "model": "mock-model" },
                    "pricing": { "input_micros_per_mtok": 1000, "output_micros_per_mtok": 2000 }
                }
            }),
        )
        .await;
    assert!(rs.is_success(), "{rs}: {rv}");

    for g in [
        json!({ "type": "app_resource", "app_id": h.app_id, "resource_id": model_id, "operation": "model.generate" }),
        json!({ "type": "user_resource", "principal_id": h.user_id, "resource_id": model_id, "operation": "model.generate" }),
    ] {
        let (gs, gv) = h.admin(Method::POST, "/api/v1/admin/grants", g).await;
        assert!(gs.is_success(), "{gs}: {gv}");
    }
}

pub(super) async fn chat_req(h: &Harness, body: Value) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header(header::HOST, &h.app_host)
        .header(header::AUTHORIZATION, format!("Bearer {}", h.token))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("chat req");
    let resp = h.router.clone().oneshot(req).await.expect("infallible");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 22).await.expect("body");
    (status, bytes.to_vec())
}
