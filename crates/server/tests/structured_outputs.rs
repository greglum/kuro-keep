//! Real-Postgres end-to-end tests for Wave 11 `/v1/chat/completions` structured outputs
//! (`response_format`) and native token-detail reporting (`prompt_tokens_details.cached_tokens`,
//! `completion_tokens_details.reasoning_tokens`).

mod gp_support;

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    routing::post,
};
use gp_support::{Harness, json_of, setup};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;

/// Spawn a mock OpenAI SSE server capturing each incoming request body and returning configurable
/// structured content and cache/reasoning usage breakdowns based on prompt markers.
async fn spawn_capturing_openai_mock() -> (String, Arc<Mutex<Vec<Value>>>) {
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

async fn setup_model(h: &Harness, conn_id: &str, preset: &str, base_url: &str, model_id: &str) {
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

async fn chat_req(h: &Harness, body: Value) -> (StatusCode, Vec<u8>) {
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

#[tokio::test]
async fn structured_outputs_capability_gating_guardrails_and_usage_details() {
    let h = setup().await;
    let (mock_url, seen) = spawn_capturing_openai_mock().await;

    // OpenAI-compatible with structured-output preset (vllm supports keyless private HTTP + structured_output)
    setup_model(&h, "vllm-so", "vllm", &mock_url, "so-openai").await;
    // Anthropic (does not support OpenAI response_format)
    setup_model(&h, "anth-so", "anthropic", &mock_url, "so-anthropic").await;
    // Gemini (supports json_object & non-strict json_schema without non-scalar enums)
    setup_model(&h, "gem-so", "gemini", &mock_url, "so-gemini").await;

    let strict_schema = json!({
        "type": "object",
        "properties": {
            "answer": { "type": "string", "description": "Final answer" }
        },
        "required": ["answer"],
        "additionalProperties": false
    });

    // 1. Strict json_schema on OpenAI-compatible preset forwards response_format and returns
    //    prompt_tokens_details.cached_tokens + completion_tokens_details.reasoning_tokens.
    let (s, b) = chat_req(
        &h,
        json!({
            "model": "so-openai",
            "messages": [{ "role": "user", "content": "Return ok JSON" }],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "answer_payload",
                    "description": "Structured answer",
                    "schema": strict_schema,
                    "strict": true
                }
            },
            "max_tokens": 32
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let v = json_of(&b);
    assert_eq!(v["usage"]["prompt_tokens"], 200);
    assert_eq!(v["usage"]["completion_tokens"], 80);
    assert_eq!(v["usage"]["total_tokens"], 280);
    assert_eq!(v["usage"]["prompt_tokens_details"]["cached_tokens"], 120);
    assert_eq!(v["usage"]["completion_tokens_details"]["reasoning_tokens"], 30);

    let forwarded = seen.lock().expect("lock").pop().expect("captured body");
    assert_eq!(forwarded["response_format"]["type"], "json_schema");
    assert_eq!(
        forwarded["response_format"]["json_schema"]["name"],
        "answer_payload"
    );
    assert_eq!(
        forwarded["response_format"]["json_schema"]["description"],
        "Structured answer"
    );
    assert_eq!(forwarded["response_format"]["json_schema"]["strict"], true);

    // 2. Streaming SSE with include_usage also carries prompt_tokens_details & completion_tokens_details.
    let (ss, sb) = chat_req(
        &h,
        json!({
            "model": "so-openai",
            "stream": true,
            "stream_options": { "include_usage": true },
            "messages": [{ "role": "user", "content": "Stream JSON object" }],
            "response_format": { "type": "json_object" },
            "max_tokens": 32
        }),
    )
    .await;
    assert_eq!(ss, StatusCode::OK, "{}", String::from_utf8_lossy(&sb));
    let sse_text = String::from_utf8(sb).expect("utf8");
    assert!(sse_text.contains("\"cached_tokens\":120"), "{sse_text}");
    assert!(sse_text.contains("\"reasoning_tokens\":30"), "{sse_text}");
    let forwarded_obj = seen.lock().expect("lock").pop().expect("captured body");
    assert_eq!(forwarded_obj["response_format"], json!({ "type": "json_object" }));

    // 3. Unsupported providers and constraints fail closed before dispatch.
    setup_model(&h, "azure-so", "azure_openai", &mock_url, "so-azure").await;
    setup_model(&h, "ollama-so", "ollama", &mock_url, "so-ollama").await;
    let max_len_schema = json!({
        "type": "object",
        "properties": { "s": { "type": "string", "maxLength": 10 } },
        "required": ["s"],
        "additionalProperties": false
    });
    for (model_id, rf) in [
        ("so-anthropic", json!({ "type": "json_object" })),
        (h.model_id.as_str(), json!({ "type": "json_object" })),
        ("so-azure", json!({ "type": "json_object" })),
        (
            "so-gemini",
            json!({ "type": "json_schema", "json_schema": { "name": "answer_payload", "schema": strict_schema, "strict": true } }),
        ),
        (
            "so-ollama",
            json!({ "type": "json_schema", "json_schema": { "name": "s", "schema": strict_schema, "strict": true } }),
        ),
        (
            "so-openai",
            json!({ "type": "json_schema", "json_schema": { "name": "bounded_str", "schema": max_len_schema, "strict": true } }),
        ),
    ] {
        let (fs, fb) = chat_req(
            &h,
            json!({ "model": model_id, "messages": [{ "role": "user", "content": "hi" }], "response_format": rf }),
        )
        .await;
        assert_eq!(
            fs,
            StatusCode::BAD_REQUEST,
            "{model_id}: {}",
            String::from_utf8_lossy(&fb)
        );
        assert_eq!(json_of(&fb)["error"]["code"], "unsupported_capability");
    }
    let (os, ob) = chat_req(
        &h,
        json!({
            "model": "so-ollama",
            "messages": [{ "role": "user", "content": "hi" }],
            "response_format": { "type": "json_schema", "json_schema": { "name": "s", "schema": strict_schema, "strict": false } }
        }),
    )
    .await;
    assert_eq!(
        os,
        StatusCode::OK,
        "ollama non-strict: {}",
        String::from_utf8_lossy(&ob)
    );

    // Non-strict-eligible schema with strict: true fails validation
    let (ns1, nb1) = chat_req(
        &h,
        json!({
            "model": "so-openai",
            "messages": [{ "role": "user", "content": "hello" }],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "open_obj",
                    "schema": {
                        "type": "object",
                        "properties": { "a": { "type": "string" } }
                    },
                    "strict": true
                }
            }
        }),
    )
    .await;
    assert_eq!(ns1, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&nb1));
    assert_eq!(json_of(&nb1)["error"]["code"], "validation_failed");

    // 4. Input guardrail blocks PII hidden inside response_format.json_schema.schema and redacts description.
    let (ps, pv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/guardrails",
            json!({
                "id": "so-pii-redact",
                "display_name": "SO PII Redact",
                "app_id": h.app_id,
                "stage": "input",
                "action": "redact",
                "priority": 10,
                "rules": [{ "kind": "pii", "kinds": ["ssn"] }]
            }),
        )
        .await;
    assert_eq!(ps, StatusCode::CREATED, "{pv}");

    // PII inside immutable schema enum/description blocks cleanly instead of corrupting schema.
    let (gs2, gb2) = chat_req(
        &h,
        json!({
            "model": "so-openai",
            "messages": [{ "role": "user", "content": "hello" }],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "leak_test",
                    "schema": {
                        "type": "object",
                        "properties": {
                            "x": { "type": "string", "description": "SSN 123-45-6789" }
                        },
                        "required": ["x"],
                        "additionalProperties": false
                    },
                    "strict": true
                }
            }
        }),
    )
    .await;
    assert_eq!(gs2, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&gb2));
    assert_eq!(json_of(&gb2)["error"]["code"], "content_filter");

    // PII inside json_schema.description is redacted cleanly before provider dispatch.
    let (gs3, gb3) = chat_req(
        &h,
        json!({
            "model": "so-openai",
            "messages": [{ "role": "user", "content": "hello" }],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "desc_redact",
                    "description": "For user 123-45-6789",
                    "schema": strict_schema,
                    "strict": true
                }
            }
        }),
    )
    .await;
    assert_eq!(gs3, StatusCode::OK, "{}", String::from_utf8_lossy(&gb3));
    let forwarded_redacted = seen.lock().expect("lock").pop().expect("captured body");
    let desc = forwarded_redacted["response_format"]["json_schema"]["description"]
        .as_str()
        .expect("description");
    assert!(
        !desc.contains("123-45-6789"),
        "SSN leaked into schema description: {desc}"
    );

    // 5. Explicit zero usage details are preserved; overshot subsets clamp to parent totals.
    let (zs, zb) = chat_req(
        &h,
        json!({ "model": "so-openai", "messages": [{ "role": "user", "content": "ZERO_DETAILS" }] }),
    )
    .await;
    assert_eq!(zs, StatusCode::OK);
    let zv = json_of(&zb);
    assert_eq!(zv["usage"]["prompt_tokens_details"]["cached_tokens"], 0);
    assert_eq!(zv["usage"]["completion_tokens_details"]["reasoning_tokens"], 0);

    let (ov_s, ov_b) = chat_req(
        &h,
        json!({ "model": "so-openai", "messages": [{ "role": "user", "content": "OVERSHOOT_DETAILS" }] }),
    )
    .await;
    assert_eq!(ov_s, StatusCode::OK);
    let ov_v = json_of(&ov_b);
    assert_eq!(ov_v["usage"]["prompt_tokens_details"]["cached_tokens"], 100);
    assert_eq!(ov_v["usage"]["completion_tokens_details"]["reasoning_tokens"], 40);

    // 7. Output guardrails decode JSON escapes (\u0031...) on both JSON and SSE, redact safely
    //    when schema permits, and block when redaction would break an enum constraint.
    let (dis_s, dis_v) = h
        .admin(
            Method::PATCH,
            "/api/v1/admin/guardrails/so-pii-redact",
            json!({ "enabled": false }),
        )
        .await;
    assert_eq!(dis_s, StatusCode::OK, "{dis_v}");
    let (ops, opv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/guardrails",
            json!({
                "id": "so-out-pii-redact",
                "display_name": "SO Out PII Redact",
                "app_id": h.app_id,
                "stage": "output",
                "action": "redact",
                "priority": 10,
                "rules": [{ "kind": "pii", "kinds": ["ssn"] }]
            }),
        )
        .await;
    assert_eq!(ops, StatusCode::CREATED, "{opv}");

    let (es1, eb1) = chat_req(
        &h,
        json!({
            "model": "so-openai",
            "messages": [{ "role": "user", "content": "ESCAPED_PII" }],
            "response_format": {
                "type": "json_schema",
                "json_schema": { "name": "ans", "schema": strict_schema, "strict": true }
            }
        }),
    )
    .await;
    assert_eq!(es1, StatusCode::OK, "{}", String::from_utf8_lossy(&eb1));
    let ev1 = json_of(&eb1);
    let content1 = ev1["choices"][0]["message"]["content"].as_str().expect("content");
    let decoded1: Value = serde_json::from_str(content1).expect("valid json after redaction");
    assert!(!decoded1["answer"].as_str().expect("ans").contains("123-45-6789"));
    assert!(
        decoded1["answer"]
            .as_str()
            .expect("ans")
            .contains("[REDACTED:SSN]")
    );

    let (es2, eb2) = chat_req(
        &h,
        json!({
            "model": "so-openai",
            "stream": true,
            "messages": [{ "role": "user", "content": "ESCAPED_PII" }],
            "response_format": { "type": "json_object" }
        }),
    )
    .await;
    assert_eq!(es2, StatusCode::OK);
    let sse2 = String::from_utf8(eb2).expect("utf8");
    assert!(
        !sse2.contains("123-45-6789") && !sse2.contains("\\u003123-45-6789"),
        "{sse2}"
    );
    assert!(sse2.contains("[REDACTED:SSN]"), "{sse2}");

    let enum_schema = json!({
        "type": "object",
        "properties": {
            "status": { "type": "string", "enum": ["123-45-6789", "ok"] }
        },
        "required": ["status"],
        "additionalProperties": false
    });
    let (en_s, en_b) = chat_req(
        &h,
        json!({
            "model": "so-openai",
            "messages": [{ "role": "user", "content": "ENUM_PII" }],
            "response_format": {
                "type": "json_schema",
                "json_schema": { "name": "enum_break", "schema": enum_schema, "strict": true }
            }
        }),
    )
    .await;
    assert_eq!(
        en_s,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&en_b)
    );
    assert_eq!(json_of(&en_b)["error"]["code"], "content_filter");
}
