//! Guardrail, stream-fragment, and provider boundaries of thought signatures.

use axum::{
    Json, Router,
    http::{Method, StatusCode, header},
    routing::post,
};
use serde_json::{Value, json};
use sqlx::types::Uuid;
use tokio::net::TcpListener;

use super::thought_signature::{SIG, assert_provider_saw_signature, request, results, setup_gemini};
use crate::gp_support::{Harness, setup};
use crate::responses_support::{
    add_model, ap, bad, ok, parse_sse, post_sse, raw_req, set_store, setup_vllm_so, tools_payload,
};

fn signature(output: &Value) -> Option<&str> {
    output[0]["extra_content"]["google"]["thought_signature"].as_str()
}

fn echo_items(sig: &str) -> Value {
    json!([
        { "type": "message", "role": "user", "content": "Weather?" },
        { "type": "function_call", "call_id": "call_a", "name": "get_weather", "arguments": "{}", "extra_content": { "google": { "thought_signature": sig } } },
        { "type": "function_call_output", "call_id": "call_a", "output": "54F" },
    ])
}

fn chat_echo(sig: &str) -> Value {
    json!({ "model": GUARDED, "max_tokens": 32, "messages": [
        { "role": "user", "content": "Weather?" },
        { "role": "assistant", "content": null, "tool_calls": [{ "id": "call_a", "type": "function", "function": { "name": "get_weather", "arguments": "{}" }, "extra_content": { "google": { "thought_signature": sig } } }] },
        { "role": "tool", "tool_call_id": "call_a", "content": "54F" },
    ] })
}

fn chat_prompt(text: &str) -> Value {
    let tool = &tools_payload()[0];
    json!({ "model": GUARDED, "max_tokens": 32, "messages": [{ "role": "user", "content": text }],
        "tools": [{ "type": "function", "function": { "name": tool["name"], "parameters": tool["parameters"] } }] })
}

const GUARDED: &str = "gem-guarded";
const OWNER: &str = "gem-owner";
const OTHER: &str = "vllm-other";

/// A signature-only match is blocked by `block` and `redact`, and passes unaltered under `audit`.
#[tokio::test]
async fn guardrail_policies_scan_thought_signatures_on_input_and_output() {
    let h = setup().await;
    let seen = setup_gemini(&h, GUARDED).await;
    for (stage, action, identity) in [
        ("input", "block", false),
        ("input", "redact", false),
        ("input", "redact", true),
        ("input", "audit", false),
        ("output", "block", false),
        ("output", "redact", false),
        ("output", "redact", true),
        ("output", "audit", false),
    ] {
        let sig = format!("{stage}_sig_{action}_{identity}");
        let id = format!("{stage}-{action}-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let mut rule = json!({ "kind": "regex", "name": "sig", "pattern": sig });
        if identity {
            // Replacing a match with itself is still a match.
            rule["replacement"] = json!(sig);
        }
        ap(&h, "/api/v1/admin/guardrails", json!({ "id": id, "display_name": id, "app_id": h.app_id, "stage": stage, "action": action, "priority": 5, "rules": [rule] })).await;
        let prompt = format!("SIG:{sig}");
        let (mut body, chat) = if stage == "input" {
            (request(GUARDED, echo_items(&sig), None), chat_echo(&sig))
        } else {
            (request(GUARDED, json!(prompt), None), chat_prompt(&prompt))
        };
        body["store"] = json!(false);
        let sent = seen.lock().expect("lock").len();
        let mut streamed = body.clone();
        streamed["stream"] = json!(true);

        if action == "audit" {
            let resp = ok(&h, body).await;
            let evs = post_sse(&h, streamed).await;
            let (name, last) = evs.last().expect("last");
            assert_eq!(name, "response.completed", "{id}: {last}");
            let (status, chat_body) = h.chat(chat).await;
            assert_eq!(status, StatusCode::OK, "{id}");
            if stage == "output" {
                assert_eq!(signature(&resp["output"]), Some(sig.as_str()), "{id}");
                assert_eq!(signature(&last["response"]["output"]), Some(sig.as_str()), "{id}");
                assert!(String::from_utf8_lossy(&chat_body).contains(&sig), "{id}");
            } else {
                for req in &seen.lock().expect("lock")[sent..] {
                    assert!(req.to_string().contains(&sig), "{id}: {req}");
                }
            }
            let hits: i64 = sqlx::query_scalar("SELECT count(*) FROM guardrail_hits WHERE policy_id = $1")
                .bind(&id)
                .fetch_one(&h.db)
                .await
                .expect("hits");
            assert_eq!(hits, 3, "{id}");
            continue;
        }

        let err = bad(&h, body, StatusCode::BAD_REQUEST).await;
        assert_eq!(err["error"]["code"], "content_filter", "{id}");
        let (_, _, raw) = raw_req(
            &h,
            &h.app_host,
            Method::POST,
            "/v1/responses",
            &h.token,
            &[],
            Some(streamed),
        )
        .await;
        let raw = String::from_utf8_lossy(&raw);
        assert!(
            raw.contains("content_filter") && !raw.contains(&sig),
            "{id}: {raw}"
        );
        let (status, chat_body) = h.chat(chat).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{id}: {}",
            String::from_utf8_lossy(&chat_body)
        );
        if stage == "input" {
            assert_eq!(seen.lock().expect("lock").len(), sent, "{id}: dispatched");
        }
    }
}

struct Fragments {
    id_first: bool,
    parts: Vec<String>,
    expected: Option<&'static str>,
}

fn fragment_cases() -> Vec<Fragments> {
    let case = |id_first, parts: &[&str], expected| Fragments {
        id_first,
        parts: parts.iter().map(|s| (*s).to_owned()).collect(),
        expected,
    };
    let half = "x".repeat(16_000);
    vec![
        case(true, &["abc", "def"], Some("abcdef")),
        case(true, &["abc", "bad fragment", "def"], None),
        case(true, &["abc", &"y".repeat(16_385), "def"], None),
        case(false, &["bad fragment", "def"], None),
        case(true, &[&half, &half, "tail"], None),
    ]
}

/// OpenAI-compatible mock: the prompt selects the case, each fragment arrives in its own chunk.
async fn setup_fragments(h: &Harness, model: &str) {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|Json(b): Json<Value>| async move {
            let prompt = b["messages"][0]["content"].as_str().unwrap_or("").to_owned();
            let frag = |p: &str| json!({ "tool_calls": [{ "index": 0, "extra_content": { "google": { "thought_signature": p } } }] });
            let head = json!({ "tool_calls": [{ "index": 0, "id": "call_f", "type": "function", "function": { "name": "get_weather", "arguments": "{}" } }] });
            let deltas = match prompt.as_str() {
                "error" => vec![frag("bad fragment")],
                "text" => vec![head, json!({ "content": "hello" }), frag("bad fragment"), json!({ "content": "world" })],
                idx => {
                    let case = &fragment_cases()[idx.parse::<usize>().unwrap_or(0)];
                    let mut out: Vec<Value> = case.parts.iter().map(|p| frag(p)).collect();
                    out.insert(usize::from(!case.id_first), head);
                    out
                }
            };
            let mut sse: String = deltas
                .iter()
                .map(|d| format!("data: {}\n\n", json!({ "choices": [{ "index": 0, "delta": d, "finish_reason": null }] })))
                .collect();
            let end = if prompt == "error" {
                json!({ "error": { "message": "overloaded" } })
            } else {
                json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }], "usage": { "prompt_tokens": 5, "completion_tokens": 5 } })
            };
            sse.push_str(&format!("data: {end}\n\ndata: [DONE]\n\n"));
            (StatusCode::OK, [(header::CONTENT_TYPE, "text/event-stream")], sse)
        }),
    );
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = l.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    let conn = json!({ "id": model, "display_name": model, "protocol": "openai_compatible", "preset": "vllm", "base_url": format!("http://{addr}/v1"), "auth": { "kind": "none" }, "allow_private_network": true });
    ap(h, "/api/v1/admin/connections", conn).await;
    add_model(h, model, json!({ "connection": model })).await;
}

/// One bad fragment, or a combined length over the cap, drops the whole signature.
#[tokio::test]
async fn a_bad_signature_fragment_invalidates_the_whole_signature() {
    let h = setup().await;
    setup_fragments(&h, "frag").await;
    for (idx, case) in fragment_cases().iter().enumerate() {
        let mut body = request("frag", json!(idx.to_string()), None);
        let json_out = ok(&h, body.clone()).await["output"].clone();
        body["stream"] = json!(true);
        let evs = post_sse(&h, body).await;
        let sse_out = evs.last().expect("last").1["response"]["output"].clone();
        for (mode, out) in [("json", json_out), ("sse", sse_out)] {
            assert_eq!(out.as_array().map(Vec::len), Some(1), "{idx} {mode}: {out}");
            assert_eq!(
                (&out[0]["call_id"], &out[0]["name"]),
                (&json!("call_f"), &json!("get_weather")),
                "{idx} {mode}"
            );
            assert_eq!(signature(&out), case.expected, "{idx} {mode}");
        }

        // The internal marker for a bad fragment never reaches Chat or Messages clients.
        let mut chat = chat_prompt(&idx.to_string());
        chat["model"] = json!("frag");
        let (_, raw) = h.chat(chat.clone()).await;
        let v: Value = serde_json::from_slice(&raw).expect("chat json");
        assert_eq!(
            signature(&v["choices"][0]["message"]["tool_calls"]),
            case.expected,
            "{idx} chat"
        );
        chat["stream"] = json!(true);
        let (_, raw) = h.chat(chat).await;
        let raw = String::from_utf8_lossy(&raw);
        assert!(!raw.contains(r#""thought_signature":"""#), "{idx}: {raw}");
        let first_call = raw.lines().find(|l| l.contains("tool_calls")).unwrap_or("");
        assert!(first_call.contains("call_f"), "{idx}: {raw}");
        let tool = &tools_payload()[0];
        let messages = json!({ "model": "frag", "max_tokens": 32, "stream": true, "messages": [{ "role": "user", "content": idx.to_string() }],
            "tools": [{ "name": tool["name"], "input_schema": tool["parameters"] }] });
        let (_, _, raw) = raw_req(
            &h,
            &h.app_host,
            Method::POST,
            "/v1/messages",
            &h.token,
            &[],
            Some(messages),
        )
        .await;
        let evs = parse_sse(&raw);
        let start = evs
            .iter()
            .find(|(n, _)| n == "content_block_start")
            .expect("block");
        assert_eq!(start.1["content_block"]["id"], "call_f", "{idx}");
    }
}

/// A bad fragment is not public output: it neither commits the response nor splits its text.
#[tokio::test]
async fn a_bad_signature_fragment_is_not_public_output() {
    let h = setup().await;
    setup_fragments(&h, "frag-public").await;
    let tool = &tools_payload()[0];
    let mut chat = chat_prompt("error");
    chat["model"] = json!("frag-public");
    let messages = json!({ "max_tokens": 32, "model": "frag-public", "messages": [{ "role": "user", "content": "error" }],
        "tools": [{ "name": tool["name"], "input_schema": tool["parameters"] }] });
    for (path, mut body) in [
        ("/v1/responses", request("frag-public", json!("error"), None)),
        ("/v1/chat/completions", chat),
        ("/v1/messages", messages),
    ] {
        body["stream"] = json!(true);
        let (status, _, raw) = raw_req(&h, &h.app_host, Method::POST, path, &h.token, &[], Some(body)).await;
        let raw = String::from_utf8_lossy(&raw);
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}: {raw}");
    }

    let mut body = request("frag-public", json!("text"), None);
    body["stream"] = json!(true);
    let evs = post_sse(&h, body).await;
    let out = &evs.last().expect("last").1["response"]["output"];
    assert_eq!(out.as_array().map(Vec::len), Some(2), "{out}");
    assert_eq!(out[1]["content"][0]["text"], "helloworld", "{out}");
    assert_eq!(signature(out), None);
}

/// Stored signatures go back only to the resource that produced the stored response, per attempt.
#[tokio::test]
async fn stored_signatures_follow_the_resource_that_produced_them() {
    let h = setup().await;
    set_store(&h, true).await;
    let seen = setup_gemini(&h, OWNER).await;
    let other = setup_vllm_so(&h, OTHER).await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let dead = closed.local_addr().expect("addr");
    drop(closed);
    let dead_id = format!("dead-{}", &Uuid::new_v4().simple().to_string()[..8]);
    add_model(
        &h,
        &dead_id,
        json!({ "provider": "http_fixture", "endpoint": format!("http://{dead}") }),
    )
    .await;
    let signed = ok(&h, request(OWNER, json!("Weather?"), None)).await;
    assert_eq!(signature(&signed["output"]), Some(SIG));

    let mut direct = request(OWNER, json!(results()), Some(&signed["id"]));
    direct["model"] = json!(OTHER);
    ok(&h, direct).await;
    let sent = other.lock().expect("lock").last().expect("request").to_string();
    assert!(
        sent.contains("call_a") && !sent.contains("extra_content"),
        "{sent}"
    );

    // A failed first attempt on another resource must not strip the owner's signature.
    for (target, keeps) in [(OWNER, true), (OTHER, false)] {
        let route = format!("sig-route-{target}");
        ap(&h, "/api/v1/admin/routes", json!({ "id": route, "display_name": route, "app_id": h.app_id, "strategy": "failover", "targets": [{ "resource_id": dead_id, "weight": 100 }, { "resource_id": target, "weight": 50 }], "enabled": true })).await;
        let mut routed = request(OWNER, json!(results()), Some(&signed["id"]));
        routed["model"] = json!(route);
        ok(&h, routed).await;
        if keeps {
            assert_provider_saw_signature(&seen, "failover to the owner");
        } else {
            let sent = other.lock().expect("lock").last().expect("request").to_string();
            assert!(!sent.contains("extra_content"), "{sent}");
        }
    }

    // A signature the client echoes keeps the Chat Completions behavior.
    let mut echo = request(OWNER, echo_items(SIG), None);
    echo["model"] = json!(OTHER);
    ok(&h, echo).await;
    let sent = other.lock().expect("lock").last().expect("request").to_string();
    assert!(sent.contains(SIG), "{sent}");
}
