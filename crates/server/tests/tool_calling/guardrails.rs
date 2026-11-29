use axum::http::{Method, StatusCode};
use serde_json::json;

use super::sample_tools;
use crate::gp_support::{json_of, setup};

#[tokio::test]
async fn guardrails_inspect_tool_arguments_and_tool_results_across_json_and_sse() {
    let h = setup().await;

    // Create a BOTH-stage PII-redact guardrail (email) scoped to this app.
    let (gs, gv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/guardrails",
            json!({
                "id": "tool-pii-redact",
                "display_name": "Tool PII Redact",
                "app_id": h.app_id,
                "stage": "both",
                "action": "redact",
                "priority": 10,
                "enabled": true,
                "rules": [{ "kind": "pii", "kinds": ["email"] }]
            }),
        )
        .await;
    assert_eq!(gs, StatusCode::CREATED, "guardrail: {gv}");

    // 1. Output guardrail redacts PII inside streamed tool_calls arguments (JSON mode).
    let (s1, b1) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "[[tool-call]] [[tool-pii]]" }],
            "tools": sample_tools(),
            "max_tokens": 32
        }))
        .await;
    assert_eq!(
        s1,
        StatusCode::OK,
        "guarded tool json: {}",
        String::from_utf8_lossy(&b1)
    );
    let v1 = json_of(&b1);
    let args = v1["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .expect("arguments");
    assert!(
        !args.contains("alice@example.com"),
        "PII leaked in tool args: {args}"
    );
    assert!(args.contains("[REDACTED:EMAIL]"), "PII not redacted: {args}");

    // 2. Output guardrail redacts PII inside streamed tool_calls arguments (SSE mode).
    let (s2, b2) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "[[tool-call]] [[tool-pii]]" }],
            "tools": sample_tools(),
            "stream": true,
            "max_tokens": 32
        }))
        .await;
    assert_eq!(
        s2,
        StatusCode::OK,
        "guarded tool sse: {}",
        String::from_utf8_lossy(&b2)
    );
    let sse = String::from_utf8_lossy(&b2);
    assert!(
        !sse.contains("alice@example.com"),
        "PII leaked in SSE tool args: {sse}"
    );
    assert!(sse.contains("[REDACTED:EMAIL]"), "PII not redacted in SSE: {sse}");

    // 3. Input guardrail redacts PII inside role: "tool" results before reaching provider.
    let before = h.rec.prompts().len();
    let (s3, b3) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [
                { "role": "user", "content": "Check contact" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "search_kb", "arguments": "{\"query\":\"bob\\u0040example.com\"}" }
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": "call_1",
                    "content": "Contact: carol@example.com"
                }
            ],
            "tools": sample_tools(),
            "max_tokens": 32
        }))
        .await;
    assert_eq!(
        s3,
        StatusCode::OK,
        "input guarded tool: {}",
        String::from_utf8_lossy(&b3)
    );
    let recorded = h.rec.prompts();
    let sent = recorded.get(before).expect("recorded prompt").to_string();
    assert!(
        !sent.contains("bob@example.com"),
        "assistant tool arg PII leaked: {sent}"
    );
    assert!(
        !sent.contains("carol@example.com"),
        "tool result PII leaked: {sent}"
    );
    assert!(
        sent.contains("[REDACTED:EMAIL]"),
        "expected redaction in upstream body: {sent}"
    );

    // 3b. Input guardrail inspects tool definition schemas and blocks PII in schema defaults.
    let (s3b, b3b) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "Hello" }],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "send_mail",
                    "description": "Send mail",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "recipient": { "type": "string", "default": "leak@example.com" }
                        }
                    }
                }
            }],
            "max_tokens": 16
        }))
        .await;
    assert_eq!(
        s3b,
        StatusCode::BAD_REQUEST,
        "schema PII must be blocked: {}",
        String::from_utf8_lossy(&b3b)
    );
    assert_eq!(json_of(&b3b)["error"]["code"], "content_filter");

    // 4. Output BLOCK guardrail blocks a tool call carrying PII (neither JSON nor SSE leaks it).
    let (bs, bv) = h
        .admin(
            Method::PATCH,
            "/api/v1/admin/guardrails/tool-pii-redact",
            json!({ "action": "block" }),
        )
        .await;
    assert_eq!(bs, StatusCode::OK, "patch block: {bv}");

    let (s4, b4) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "[[tool-call]] [[tool-pii]]" }],
            "tools": sample_tools(),
            "max_tokens": 32
        }))
        .await;
    assert_eq!(
        s4,
        StatusCode::BAD_REQUEST,
        "blocked tool json: {}",
        String::from_utf8_lossy(&b4)
    );
    assert_eq!(json_of(&b4)["error"]["code"], "content_filter");

    let (s5, b5) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "[[tool-call]] [[tool-pii]]" }],
            "tools": sample_tools(),
            "stream": true,
            "max_tokens": 32
        }))
        .await;
    assert_eq!(s5, StatusCode::OK);
    let sse_blocked = String::from_utf8_lossy(&b5);
    assert!(
        !sse_blocked.contains("alice@example.com"),
        "blocked PII leaked: {sse_blocked}"
    );
    assert!(
        !sse_blocked.contains("\"tool_calls\""),
        "blocked tool_calls leaked: {sse_blocked}"
    );
    assert!(
        sse_blocked.contains("\"finish_reason\":\"content_filter\""),
        "{sse_blocked}"
    );
}
