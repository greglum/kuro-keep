//! Shared HTTP/SSE/database helpers for `anthropic_messages` integration tests.

use std::{
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::to_bytes,
    http::{HeaderMap, Method, StatusCode, header},
    routing::post,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;

use crate::gp_support::{Harness, json_of};

mod prompt_cache;
mod stream_format;

pub fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

pub async fn post_msg(h: &Harness, extra: &[(&str, &str)], body: Value) -> (StatusCode, HeaderMap, Vec<u8>) {
    let req = h.req(Method::POST, &h.app_host, "/v1/messages", extra, Some(body));
    let resp = h.router.clone().oneshot(req).await.expect("infallible");
    let (s, hdrs) = (resp.status(), resp.headers().clone());
    let bytes = to_bytes(resp.into_body(), 1 << 22).await.expect("body");
    (s, hdrs, bytes.to_vec())
}

pub async fn x_msg(h: &Harness, body: Value) -> (StatusCode, HeaderMap, Vec<u8>) {
    post_msg(h, &[("x-api-key", &h.token)], body).await
}

pub fn user_body(model: &str, text: &str, stream: bool) -> Value {
    json!({
        "model": model, "max_tokens": 32, "stream": stream,
        "messages": [{ "role": "user", "content": text }]
    })
}

pub async fn admin_post(h: &Harness, path: &str, body: Value) -> Value {
    let (s, v) = h.admin(Method::POST, path, body).await;
    assert_eq!(s, StatusCode::CREATED, "POST {path}: {v}");
    v
}

pub async fn paid_count(h: &Harness) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM paid_operations WHERE app_id = $1")
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("paid_count")
}

pub fn hdr<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

pub fn assert_err(res: (StatusCode, HeaderMap, Vec<u8>), status: StatusCode, err_type: &str) -> Value {
    assert_eq!(res.0, status, "body: {}", String::from_utf8_lossy(&res.2));
    let v = json_of(&res.2);
    assert_eq!(v["type"], "error", "body: {v}");
    assert_eq!(v["error"]["type"], err_type, "body: {v}");
    assert!(
        v["error"]["message"].as_str().is_some_and(|m| !m.is_empty()),
        "body: {v}"
    );
    v
}

pub fn parse_sse(raw: &str) -> Vec<(String, Value)> {
    let (mut out, mut ev, mut data) = (Vec::new(), None::<String>, Vec::new());
    for line in raw.lines() {
        if line.is_empty() {
            if let Some(name) = ev.take() {
                let v: Value = serde_json::from_str(&data.join("\n")).expect("sse json");
                out.push((name, v));
                data.clear();
            }
        } else if let Some(name) = line.strip_prefix("event: ") {
            ev = Some(name.trim().to_owned());
        } else if let Some(d) = line.strip_prefix("data: ") {
            data.push(d.to_owned());
        }
    }
    if let Some(name) = ev.take() {
        out.push((name, serde_json::from_str(&data.join("\n")).expect("sse tail")));
    }
    out
}

pub fn sample_tools() -> Value {
    json!([
        {
            "type": "custom", "name": "get_weather", "description": "Fetch weather.",
            "input_schema": { "type": "object", "properties": { "city": { "type": "string" } }, "required": ["city"] }
        },
        {
            "name": "search_kb", "description": "Search KB.",
            "input_schema": { "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"] }
        }
    ])
}

/// Register and grant a model backed by a local Anthropic upstream that reports 100 uncached,
/// 200 cache-write and 500 cache-read input tokens.
pub async fn cached_usage_model(h: &Harness, id: &str) {
    let pricing = json!({ "input_micros_per_mtok": 1000, "output_micros_per_mtok": 1000 });
    cached_usage_model_priced(h, id, pricing).await;
}

/// `cached_usage_model` with the given pricing. Returns the request bodies the upstream received.
pub async fn cached_usage_model_priced(h: &Harness, id: &str, pricing: Value) -> Arc<Mutex<Vec<Value>>> {
    const SSE: &str = r#"data: {"type":"message_start","message":{"usage":{"input_tokens":100,"cache_creation_input_tokens":200,"cache_read_input_tokens":500,"output_tokens":1}}}

data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}

data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":50}}

data: {"type":"message_stop"}

"#;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |axum::Json(body): axum::Json<Value>| async move {
            record.lock().expect("record").push(body);
            ([(header::CONTENT_TYPE, "text/event-stream")], SSE)
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, upstream).await });

    let secret = h.kernel.config.connection_secrets_dir.join(format!("{id}-key"));
    std::fs::write(&secret, "test-secret-key").expect("write secret");
    admin_post(
        h,
        "/api/v1/admin/connections",
        json!({
            "id": id, "display_name": id, "protocol": "anthropic", "preset": "anthropic",
            "base_url": format!("http://{addr}"), "allow_private_network": true,
            "auth": { "kind": "api_key_header", "secret": format!("file:{}", secret.display()) }
        }),
    )
    .await;
    admin_post(
        h,
        "/api/v1/admin/resources",
        json!({
            "id": id, "kind": "model", "display_name": id,
            "config": { "connection": id, "generate": { "model": "mock" }, "pricing": pricing }
        }),
    )
    .await;
    for grant in [
        json!({ "type": "app_resource", "app_id": h.app_id, "resource_id": id, "operation": "model.generate" }),
        json!({ "type": "user_resource", "principal_id": h.user_id, "resource_id": id, "operation": "model.generate" }),
    ] {
        let (s, v) = h.admin(Method::POST, "/api/v1/admin/grants", grant).await;
        assert!(s.is_success(), "{s}: {v}");
    }
    seen
}
