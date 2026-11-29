//! Helpers and capturing vLLM mock server for `openai_responses` integration tests.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    http::{HeaderMap, Method, StatusCode, header},
    routing::post,
};
use serde_json::{Value, json};
use sqlx::types::Uuid;
use tokio::net::TcpListener;

use crate::gp_support::{Harness, json_of};

pub fn idem_key(tag: &str) -> String {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    format!("v1.{ts}.{tag:0>20}")
}

pub fn parse_sse(raw: &[u8]) -> Vec<(String, Value)> {
    String::from_utf8_lossy(raw)
        .split("\n\n")
        .filter_map(|blk| {
            let (mut ev, mut data) = (String::new(), Vec::new());
            for line in blk.lines() {
                if let Some(r) = line.strip_prefix("event:") {
                    ev = r.trim().to_owned();
                } else if let Some(r) = line.strip_prefix("data:") {
                    data.push(r.trim());
                }
            }
            (!ev.is_empty()).then(|| {
                let s = data.join("\n");
                (ev, serde_json::from_str(&s).unwrap_or(Value::String(s)))
            })
        })
        .collect()
}

pub async fn raw_req(
    h: &Harness,
    host: &str,
    m: Method,
    path: &str,
    tok: &str,
    hdrs: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let auth = format!("Bearer {tok}");
    let mut all = vec![("authorization", auth.as_str())];
    all.extend_from_slice(hdrs);
    let resp = tower::ServiceExt::oneshot(h.router.clone(), h.req(m, host, path, &all, body))
        .await
        .expect("ok");
    let st = resp.status();
    let hd = resp.headers().clone();
    let b = axum::body::to_bytes(resp.into_body(), 1 << 22).await.expect("b");
    (st, hd, b.to_vec())
}

pub async fn send_json(
    h: &Harness,
    host: &str,
    m: Method,
    path: &str,
    tok: &str,
    body: Option<Value>,
    exp: StatusCode,
) -> Value {
    let auth = format!("Bearer {tok}");
    let (s, b) = h
        .send(h.req(m, host, path, &[("authorization", &auth)], body))
        .await;
    let v = json_of(&b);
    assert_eq!(s, exp, "{path}: {v}");
    v
}

pub async fn ok(h: &Harness, body: Value) -> Value {
    send_json(
        h,
        &h.app_host,
        Method::POST,
        "/v1/responses",
        &h.token,
        Some(body),
        StatusCode::OK,
    )
    .await
}

pub async fn bad(h: &Harness, body: Value, exp: StatusCode) -> Value {
    send_json(
        h,
        &h.app_host,
        Method::POST,
        "/v1/responses",
        &h.token,
        Some(body),
        exp,
    )
    .await
}

pub async fn id_st(h: &Harness, host: &str, m: Method, tok: &str, id: &str, exp: StatusCode) -> Value {
    let p = format!("/v1/responses/{id}");
    send_json(h, host, m, &p, tok, None, exp).await
}

pub async fn post_sse(h: &Harness, body: Value) -> Vec<(String, Value)> {
    let (s, hd, raw) = raw_req(
        h,
        &h.app_host,
        Method::POST,
        "/v1/responses",
        &h.token,
        &[],
        Some(body),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        hd.get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.contains("text/event-stream"))
    );
    parse_sse(&raw)
}

pub async fn ap(h: &Harness, path: &str, body: Value) -> Value {
    let (s, v) = h.admin(Method::POST, path, body).await;
    assert_eq!(s, StatusCode::CREATED, "{path}: {v}");
    v
}

pub async fn new_key(h: &Harness, name: &str, app_id: &str, pid: Uuid) -> String {
    let kv = ap(
        h,
        "/api/v1/admin/api-keys",
        json!({ "name": name, "app_id": app_id, "principal_id": pid }),
    )
    .await;
    kv["token"].as_str().expect("tok").to_owned()
}

pub async fn set_store(h: &Harness, on: bool) {
    let p = format!("/api/v1/admin/apps/{}", h.app_id);
    let (s, v) = h.admin(Method::PATCH, &p, json!({ "store_threads": on })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

pub async fn grant_gen(h: &Harness, app_id: &str, pid: Option<Uuid>, res: &str) {
    let aq = "INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1,$2,'model.generate') ON CONFLICT DO NOTHING";
    sqlx::query(aq)
        .bind(app_id)
        .bind(res)
        .execute(&h.db)
        .await
        .expect("ag");
    if let Some(p) = pid {
        let uq = "INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1,$2,'model.generate') ON CONFLICT DO NOTHING";
        sqlx::query(uq)
            .bind(p)
            .bind(res)
            .execute(&h.db)
            .await
            .expect("ug");
    }
}

pub async fn add_model(h: &Harness, id: &str, mut cfg: Value) {
    cfg["generate"] = json!({ "model": "fixture-gen" });
    cfg["pricing"] = json!({ "input_micros_per_mtok": 1000, "output_micros_per_mtok": 2000 });
    ap(
        h,
        "/api/v1/admin/resources",
        json!({ "id": id, "kind": "model", "display_name": id, "config": cfg }),
    )
    .await;
    grant_gen(h, &h.app_id, Some(h.user_id), id).await;
}

pub async fn access(h: &Harness, pid: Uuid, app_id: &str) {
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1,$2)")
        .bind(pid)
        .bind(app_id)
        .execute(&h.db)
        .await
        .expect("ua");
}

pub async fn count_resp(h: &Harness) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM responses WHERE app_id = $1")
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("cnt")
}

pub fn txt(v: &Value) -> &str {
    v["output"][0]["content"][0]["text"].as_str().expect("txt")
}

pub fn resp_uuid(id: &str) -> Uuid {
    Uuid::parse_str(id.strip_prefix("resp_").expect("p")).expect("u")
}

pub fn ev_has(evs: &[(String, Value)], name: &str) -> bool {
    evs.iter().any(|(n, _)| n == name)
}

pub async fn setup_vllm_so(h: &Harness) -> Arc<Mutex<Vec<Value>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sc = seen.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(b): Json<Value>| {
            let sc = sc.clone();
            async move {
                sc.lock().expect("lock").push(b);
                let c1 = json!({"id":"s","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":r#"{"answer":"ok"}"#},"finish_reason":null}]});
                let c2 = json!({"id":"s","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
                let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
                (StatusCode::OK, [(header::CONTENT_TYPE, "text/event-stream")], sse)
            }
        }),
    );
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = l.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    let conn = json!({ "id": "vllm-so", "display_name": "vllm-so", "protocol": "openai_compatible", "preset": "vllm", "base_url": format!("http://{addr}/v1"), "auth": { "kind": "none" }, "allow_private_network": true });
    ap(h, "/api/v1/admin/connections", conn).await;
    add_model(h, "so-vllm", json!({ "connection": "vllm-so" })).await;
    seen
}

pub fn tools_payload() -> Value {
    json!([{ "type": "function", "name": "get_weather", "description": "Fetch weather.", "parameters": { "type": "object", "properties": { "city": { "type": "string" } }, "required": ["city"] } }])
}
