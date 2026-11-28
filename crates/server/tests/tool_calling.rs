//! End-to-end integration tests for Wave 5 native tool / function-calling passthrough on
//! `/v1/chat/completions`: sync JSON, SSE streaming, multi-turn `role: "tool"` pairing,
//! fail-closed validation (orphan tool result, unknown tool_choice, Cohere unsupported_capability,
//! app-generate rejection), and input/output guardrails on tool arguments and results.

mod gp_support;

use axum::http::{Method, StatusCode};
use gp_support::{json_of, setup};
use serde_json::{Value, json};

fn sample_tools() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "search_kb",
                "description": "Search the internal knowledge base.",
                "parameters": {
                    "type": "object",
                    "properties": { "query": { "type": "string" } },
                    "required": ["query"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_weather",
                "description": "Fetch current weather.",
                "parameters": {
                    "type": "object",
                    "properties": { "city": { "type": "string" } },
                    "required": ["city"]
                }
            }
        }
    ])
}

#[tokio::test]
async fn openai_chat_tool_calling_sync_stream_multiturn_and_validation() {
    let h = setup().await;

    // 1. Sync JSON tool call with named tool_choice -> finish_reason=tool_calls, content=null.
    let (s, b) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "Find Q4 revenue" }],
            "tools": sample_tools(),
            "tool_choice": { "type": "function", "function": { "name": "get_weather" } },
            "max_tokens": 32
        }))
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "sync tool call: {}",
        String::from_utf8_lossy(&b)
    );
    let v = json_of(&b);
    let choice = &v["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    assert!(choice["message"]["content"].is_null());
    let tc = &choice["message"]["tool_calls"][0];
    let first_call_id = tc["id"].as_str().expect("first tool call id").to_owned();
    assert!(
        first_call_id.starts_with("call_fixture_"),
        "expected fixture call id: {first_call_id}"
    );
    assert_eq!(tc["type"], "function");
    assert_eq!(tc["function"]["name"], "get_weather");
    assert_eq!(tc["function"]["arguments"], "{\"query\":\"hello\"}");

    // 1b. Two successive tool-producing turns followed by a third request replaying both turns
    //     (verifies generated call IDs never collide across turns).
    let (s1b, b1b) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [
                { "role": "user", "content": "Weather in Seattle?" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": first_call_id,
                        "type": "function",
                        "function": { "name": "get_weather", "arguments": "{\"city\":\"Seattle\"}" }
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": first_call_id,
                    "content": "54F"
                },
                { "role": "user", "content": "[[tool-call]] Now search KB" }
            ],
            "tools": sample_tools(),
            "max_tokens": 32
        }))
        .await;
    assert_eq!(
        s1b,
        StatusCode::OK,
        "second tool turn: {}",
        String::from_utf8_lossy(&b1b)
    );
    let v1b = json_of(&b1b);
    let second_call_id = v1b["choices"][0]["message"]["tool_calls"][0]["id"]
        .as_str()
        .expect("second tool call id")
        .to_owned();
    assert_ne!(
        first_call_id, second_call_id,
        "successive tool turns must emit distinct call IDs"
    );

    // 2. Multi-turn follow-up replaying BOTH tool turns -> normal answer.
    let (s2, b2) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [
                { "role": "user", "content": "Weather in Seattle?" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": first_call_id,
                        "type": "function",
                        "function": { "name": "get_weather", "arguments": "{\"city\":\"Seattle\"}" }
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": first_call_id,
                    "name": "get_weather",
                    "content": "54F"
                },
                { "role": "user", "content": "And the KB?" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": second_call_id,
                        "type": "function",
                        "function": { "name": "search_kb", "arguments": "{\"query\":\"rain\"}" }
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": second_call_id,
                    "content": "54F and rainy"
                }
            ],
            "tools": sample_tools(),
            "max_tokens": 32
        }))
        .await;
    assert_eq!(s2, StatusCode::OK, "multiturn: {}", String::from_utf8_lossy(&b2));
    let v2 = json_of(&b2);
    assert_eq!(v2["choices"][0]["finish_reason"], "stop");
    let content = v2["choices"][0]["message"]["content"].as_str().unwrap_or("");
    assert!(
        content.contains("54F and rainy"),
        "answer should echo tool output: {content}"
    );

    // 3. Streaming SSE tool call with stream_options.include_usage.
    let (s3, b3) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "[[tool-call]] look it up" }],
            "tools": sample_tools(),
            "stream": true,
            "stream_options": { "include_usage": true },
            "max_tokens": 32
        }))
        .await;
    assert_eq!(
        s3,
        StatusCode::OK,
        "sse tool call: {}",
        String::from_utf8_lossy(&b3)
    );
    let sse = String::from_utf8_lossy(&b3);
    assert!(
        sse.contains("\"tool_calls\""),
        "SSE must carry tool_calls deltas: {sse}"
    );
    assert!(
        sse.contains("\"name\":\"search_kb\""),
        "SSE must carry function name: {sse}"
    );
    assert!(
        sse.contains("\"finish_reason\":\"tool_calls\""),
        "SSE finish_reason: {sse}"
    );
    assert!(sse.contains("\"prompt_tokens\""), "SSE usage chunk: {sse}");
    assert!(sse.contains("data: [DONE]"), "SSE terminator: {sse}");

    // 4. Validation: orphan tool message without preceding assistant tool_call_id -> 400.
    let (s4, b4) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "tool", "tool_call_id": "call_unknown", "content": "42" }
            ],
            "max_tokens": 16
        }))
        .await;
    assert_eq!(
        s4,
        StatusCode::BAD_REQUEST,
        "orphan tool: {}",
        String::from_utf8_lossy(&b4)
    );

    // 5. Validation: tool_choice naming unknown tool -> 400.
    let (s5, b5) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "hi" }],
            "tools": sample_tools(),
            "tool_choice": { "type": "function", "function": { "name": "does_not_exist" } },
            "max_tokens": 16
        }))
        .await;
    assert_eq!(
        s5,
        StatusCode::BAD_REQUEST,
        "unknown tool_choice: {}",
        String::from_utf8_lossy(&b5)
    );

    // 6. Validation: tool_choice without tools -> 400.
    let (s5b, _) = h
        .chat(json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "hi" }],
            "tool_choice": "auto",
            "max_tokens": 16
        }))
        .await;
    assert_eq!(s5b, StatusCode::BAD_REQUEST);

    // 7. Validation: duplicate assistant tool_call_id, missing tool result, duplicate tool
    //    result, out-of-turn tool result, and parallel_tool_calls without tools -> 400.
    for bad_body in [
        json!({
            "model": h.model_id,
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        { "id": "dup_1", "type": "function", "function": { "name": "search_kb", "arguments": "{}" } },
                        { "id": "dup_1", "type": "function", "function": { "name": "get_weather", "arguments": "{}" } }
                    ]
                }
            ],
            "tools": sample_tools(),
            "max_tokens": 16
        }),
        // Missing tool result for assistant tool_call.
        json!({
            "model": h.model_id,
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        { "id": "m_1", "type": "function", "function": { "name": "search_kb", "arguments": "{}" } }
                    ]
                }
            ],
            "tools": sample_tools(),
            "max_tokens": 16
        }),
        // Duplicate tool result for the same tool_call_id.
        json!({
            "model": h.model_id,
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        { "id": "d_1", "type": "function", "function": { "name": "search_kb", "arguments": "{}" } }
                    ]
                },
                { "role": "tool", "tool_call_id": "d_1", "content": "a" },
                { "role": "tool", "tool_call_id": "d_1", "content": "b" }
            ],
            "tools": sample_tools(),
            "max_tokens": 16
        }),
        // Tool result separated from assistant call by a user turn.
        json!({
            "model": h.model_id,
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        { "id": "sep_1", "type": "function", "function": { "name": "search_kb", "arguments": "{}" } }
                    ]
                },
                { "role": "user", "content": "intervening" },
                { "role": "tool", "tool_call_id": "sep_1", "content": "late" }
            ],
            "tools": sample_tools(),
            "max_tokens": 16
        }),
        // Tool result separated from assistant call by a developer turn.
        json!({
            "model": h.model_id,
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        { "id": "sep_dev_1", "type": "function", "function": { "name": "search_kb", "arguments": "{}" } }
                    ]
                },
                { "role": "developer", "content": "intervening developer instruction" },
                { "role": "tool", "tool_call_id": "sep_dev_1", "content": "late" }
            ],
            "tools": sample_tools(),
            "max_tokens": 16
        }),
        // parallel_tool_calls without tools.
        json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "hi" }],
            "parallel_tool_calls": false,
            "max_tokens": 16
        }),
    ] {
        let (sb, bb) = h.chat(bad_body).await;
        assert_eq!(
            sb,
            StatusCode::BAD_REQUEST,
            "expected 400: {}",
            String::from_utf8_lossy(&bb)
        );
    }

    // 8. App generate route refuses role: "tool" (422) to keep /_mw contract unchanged.
    let (s6, _) = h
        .app_api(
            Method::POST,
            &format!("/_mw/api/v1/models/{}/generate", h.model_id),
            json!({
                "messages": [{ "role": "tool", "content": "x", "tool_call_id": "c1" }],
                "max_tokens": 16
            }),
        )
        .await;
    assert_eq!(s6, StatusCode::UNPROCESSABLE_ENTITY);
}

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
