//! Pre-public hardening integration tests for idempotent retries and concurrent first-attempts
//! across `/v1/chat/completions`, `/v1/embeddings`, `/_mw/api/v1/models/{id}/generate`, and
//! `/_mw/api/v1/models/{id}/embed`, ensuring atomic guardrail hit deduplication and replay under lock.

mod gp_support;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
    routing::post,
};
use gp_support::{CSRF, Harness, json_of, setup};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

async fn send_with_headers(h: &Harness, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let resp = h.router.clone().oneshot(req).await.expect("infallible");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 1 << 22).await.expect("body");
    (status, headers, bytes.to_vec())
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_else(|| panic!("missing header {name}"))
}

fn sse_start_request_id(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if line == "event: start"
            && let Some(data_line) = lines.next()
            && let Some(payload) = data_line.strip_prefix("data: ")
        {
            let v: Value = serde_json::from_str(payload).expect("valid start event json");
            return v["request_id"]
                .as_str()
                .expect("start event request_id")
                .to_owned();
        }
    }
    panic!("missing SSE start event in stream: {text}");
}

async fn spawn_embed_mock() -> (String, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = calls.clone();
    let app = Router::new().route(
        "/v1/embeddings",
        post(move |Json(body): Json<Value>| {
            let calls_c = calls_c.clone();
            async move {
                calls_c.fetch_add(1, Ordering::SeqCst);
                let n = body["input"].as_array().map_or(1, Vec::len);
                let data: Vec<Value> = (0..n)
                    .map(|index| json!({ "object": "embedding", "index": index, "embedding": [1.0, 0.5, 0.25, index as f32] }))
                    .collect();
                (
                    StatusCode::OK,
                    Json(json!({
                        "object": "list",
                        "data": data,
                        "usage": { "prompt_tokens": 10, "total_tokens": 10 }
                    })),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), calls)
}

async fn hit_count(h: &Harness) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM guardrail_hits WHERE app_id = $1")
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("hit count")
}

async fn clear_all_locks(h: &Harness) {
    let (s, v) = h
        .admin(Method::GET, "/api/v1/admin/guardrails/locks", Value::Null)
        .await;
    assert_eq!(s, StatusCode::OK, "list locks: {v}");
    for item in v["items"].as_array().expect("items") {
        if item["app_id"].as_str() == Some(&h.app_id) && item["cleared_at"].is_null() {
            let id = item["id"].as_str().expect("lock id");
            let (ds, _) = h
                .admin(
                    Method::DELETE,
                    &format!("/api/v1/admin/guardrails/locks/{id}"),
                    json!({}),
                )
                .await;
            assert_eq!(ds, StatusCode::OK);
        }
    }
}

async fn create_ssn_lock_guardrail(h: &Harness, id: &str) {
    let (gs, gv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/guardrails",
            json!({
                "id": id, "display_name": "Dedup Lock", "app_id": h.app_id,
                "stage": "input", "action": "redact", "priority": 10,
                "rules": [{ "kind": "pii", "kinds": ["ssn"] }],
                "hit_limit": { "max_hits": 1, "window_minutes": 60, "lock_minutes": 60, "message": "Locked" }
            }),
        )
        .await;
    assert_eq!(gs, StatusCode::CREATED, "guardrail: {gv}");
}

static HARNESS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn prepublic_idempotent_retries_dedup_hits_and_replay_under_lock() {
    let _guard = HARNESS_LOCK.lock().await;
    let h = setup().await;
    let tag = &h.app_id[6..];
    let embed_conn_id = format!("prepub-emb-conn-{tag}");
    let guardrail_id = format!("dedup-lock-{tag}");
    let embed_id = format!("emb-{tag}");

    let (embed_url, embed_calls) = spawn_embed_mock().await;
    let (cs, cv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/connections",
            json!({
                "id": embed_conn_id,
                "display_name": "Prepub Embed Mock",
                "protocol": "openai_compatible",
                "preset": "vllm",
                "base_url": embed_url,
                "auth": { "kind": "none" },
                "allow_private_network": true,
            }),
        )
        .await;
    assert!(cs.is_success(), "embed conn: {cs}: {cv}");
    let (rs, rv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            json!({
                "id": embed_id, "kind": "model", "display_name": "Embed Res",
                "config": {
                    "connection": embed_conn_id,
                    "embed": { "model": "fixture-emb", "version": "1", "dimensions": 4 },
                    "pricing": { "input_micros_per_mtok": 100_000, "output_micros_per_mtok": 0 }
                }
            }),
        )
        .await;
    assert_eq!(rs, StatusCode::CREATED, "embed res: {rv}");
    sqlx::query(
        "INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1,$2,'model.embed')",
    )
    .bind(&h.app_id)
    .bind(&embed_id)
    .execute(&h.db)
    .await
    .expect("app embed grant");
    sqlx::query("INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1,$2,'model.embed')")
        .bind(h.user_id)
        .bind(&embed_id)
        .execute(&h.db)
        .await
        .expect("user embed grant");

    create_ssn_lock_guardrail(&h, &guardrail_id).await;

    let now = unix_secs();
    let auth = format!("Bearer {}", h.token);
    let app_origin = format!("http://{}", h.app_host);
    let mut expected_hits = 0i64;

    // 1. /v1/chat/completions retry replays 200 with original request_id and 1 provider dispatch.
    let k1 = format!("v1.{now}.chatretry0000001");
    let k1_new = format!("v1.{now}.chatnewkey0000002");
    let chat_body =
        json!({ "model": h.model_id, "messages": [{ "role": "user", "content": "SSN 123-45-6789" }] });
    let prompts_before = h.rec.prompts().len();
    let (s0, hdrs0, b0) = send_with_headers(
        &h,
        h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth), ("idempotency-key", &k1)],
            Some(chat_body.clone()),
        ),
    )
    .await;
    assert_eq!(
        s0,
        StatusCode::OK,
        "chat attempt 0: {}",
        String::from_utf8_lossy(&b0)
    );
    let orig_chat_id = header_str(&hdrs0, "x-mw-request-id").to_owned();

    let (s1, _hdrs1, b1) = send_with_headers(
        &h,
        h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth), ("idempotency-key", &k1)],
            Some(chat_body.clone()),
        ),
    )
    .await;
    assert_eq!(
        s1,
        StatusCode::OK,
        "chat attempt 1: {}",
        String::from_utf8_lossy(&b1)
    );
    let dup_chat = json_of(&b1);
    assert_eq!(dup_chat["duplicate"], true, "chat duplicate flag: {dup_chat}");
    assert_eq!(
        dup_chat["request_id"], orig_chat_id,
        "chat duplicate id: {dup_chat}"
    );
    assert_eq!(h.rec.prompts().len(), prompts_before + 1);
    expected_hits += 1;
    assert_eq!(hit_count(&h).await, expected_hits);

    let (ls, _) = h
        .send(h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth), ("idempotency-key", &k1_new)],
            Some(chat_body),
        ))
        .await;
    assert_eq!(ls, StatusCode::FORBIDDEN);
    clear_all_locks(&h).await;

    // 2. /v1/embeddings retry replays 200 with original request_id and 1 provider dispatch.
    let k2 = format!("v1.{now}.embv1retry000001");
    let emb_v1_body = json!({ "model": embed_id, "input": ["SSN 123-45-6789"] });
    let embed_before = embed_calls.load(Ordering::SeqCst);
    let emb_req = |key: &str| {
        Request::builder()
            .method(Method::POST)
            .uri("/v1/embeddings")
            .header(header::HOST, &h.app_host)
            .header(header::AUTHORIZATION, &auth)
            .header("Idempotency-Key", key)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(emb_v1_body.to_string()))
            .expect("req")
    };
    let (es0, eh0, eb0) = send_with_headers(&h, emb_req(&k2)).await;
    assert_eq!(
        es0,
        StatusCode::OK,
        "v1 embeddings 0: {}",
        String::from_utf8_lossy(&eb0)
    );
    let orig_emb_v1_id = header_str(&eh0, "x-mw-request-id").to_owned();

    let (es1, _eh1, eb1) = send_with_headers(&h, emb_req(&k2)).await;
    assert_eq!(
        es1,
        StatusCode::OK,
        "v1 embeddings 1: {}",
        String::from_utf8_lossy(&eb1)
    );
    let dup_emb_v1 = json_of(&eb1);
    assert_eq!(dup_emb_v1["duplicate"], true, "v1 emb duplicate: {dup_emb_v1}");
    assert_eq!(
        dup_emb_v1["request_id"], orig_emb_v1_id,
        "v1 emb id: {dup_emb_v1}"
    );
    assert_eq!(embed_calls.load(Ordering::SeqCst), embed_before + 1);
    expected_hits += 1;
    assert_eq!(hit_count(&h).await, expected_hits);
    clear_all_locks(&h).await;

    // 3. /_mw/api/v1/models/{id}/generate retry replays with original request_id and 1 dispatch.
    let k3 = format!("v1.{now}.appgenretry00001");
    let gen_body =
        json!({ "messages": [{ "role": "user", "content": "SSN 123-45-6789" }], "max_tokens": 32 });
    let prompts_before = h.rec.prompts().len();
    let gen_req = || {
        h.req(
            Method::POST,
            &h.app_host,
            &format!("/_mw/api/v1/models/{}/generate", h.model_id),
            &[
                ("cookie", &h.app_cookie),
                ("x-csrf-token", CSRF),
                ("origin", &app_origin),
                ("idempotency-key", &k3),
            ],
            Some(gen_body.clone()),
        )
    };
    let (gs0, _gh0, gb0) = send_with_headers(&h, gen_req()).await;
    assert_eq!(
        gs0,
        StatusCode::OK,
        "app generate 0: {}",
        String::from_utf8_lossy(&gb0)
    );
    let orig_gen_id = sse_start_request_id(&gb0);

    let (gs1, _gh1, gb1) = send_with_headers(&h, gen_req()).await;
    assert_eq!(
        gs1,
        StatusCode::OK,
        "app generate 1: {}",
        String::from_utf8_lossy(&gb1)
    );
    let dup_gen = json_of(&gb1);
    assert_eq!(dup_gen["duplicate"], true, "generate dup: {dup_gen}");
    assert_eq!(dup_gen["request_id"], orig_gen_id, "generate id: {dup_gen}");
    assert_eq!(h.rec.prompts().len(), prompts_before + 1);
    expected_hits += 1;
    assert_eq!(hit_count(&h).await, expected_hits);
    clear_all_locks(&h).await;

    // 4. /_mw/api/v1/models/{id}/embed retry replays with original request_id and 1 dispatch.
    let k4 = format!("v1.{now}.appembretry00001");
    let emb_body = json!({ "inputs": ["SSN 123-45-6789"] });
    let embed_before = embed_calls.load(Ordering::SeqCst);
    let app_emb_req = || {
        h.req(
            Method::POST,
            &h.app_host,
            &format!("/_mw/api/v1/models/{embed_id}/embed"),
            &[
                ("cookie", &h.app_cookie),
                ("x-csrf-token", CSRF),
                ("origin", &app_origin),
                ("idempotency-key", &k4),
            ],
            Some(emb_body.clone()),
        )
    };
    let (ae0, ab0) = h.send(app_emb_req()).await;
    assert_eq!(
        ae0,
        StatusCode::OK,
        "app embed 0: {}",
        String::from_utf8_lossy(&ab0)
    );
    let orig_app_emb_id = json_of(&ab0)["request_id"]
        .as_str()
        .expect("app embed 0 request_id")
        .to_owned();

    let (ae1, ab1) = h.send(app_emb_req()).await;
    assert_eq!(
        ae1,
        StatusCode::OK,
        "app embed 1: {}",
        String::from_utf8_lossy(&ab1)
    );
    let dup_app_emb = json_of(&ab1);
    assert_eq!(dup_app_emb["duplicate"], true, "app embed dup: {dup_app_emb}");
    assert_eq!(
        dup_app_emb["request_id"], orig_app_emb_id,
        "app embed id: {dup_app_emb}"
    );
    assert_eq!(embed_calls.load(Ordering::SeqCst), embed_before + 1);
    expected_hits += 1;
    assert_eq!(hit_count(&h).await, expected_hits);
}

#[tokio::test]
async fn prepublic_concurrent_first_attempts_on_chat_dedup_hits_and_replay() {
    let _guard = HARNESS_LOCK.lock().await;
    let h = setup().await;
    let tag = &h.app_id[6..];
    create_ssn_lock_guardrail(&h, &format!("conc-lock-{tag}")).await;

    let now = unix_secs();
    let auth = format!("Bearer {}", h.token);
    let key = format!("v1.{now}.chatconcurrent01");
    let chat_body =
        json!({ "model": h.model_id, "messages": [{ "role": "user", "content": "SSN 123-45-6789" }] });
    let prompts_before = h.rec.prompts().len();

    let mk_req = || {
        h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth), ("idempotency-key", &key)],
            Some(chat_body.clone()),
        )
    };
    let ((s_a, h_a, b_a), (s_b, h_b, b_b)) =
        tokio::join!(send_with_headers(&h, mk_req()), send_with_headers(&h, mk_req()));

    assert_eq!(
        s_a,
        StatusCode::OK,
        "concurrent A: {}",
        String::from_utf8_lossy(&b_a)
    );
    assert_eq!(
        s_b,
        StatusCode::OK,
        "concurrent B: {}",
        String::from_utf8_lossy(&b_b)
    );

    let v_a = json_of(&b_a);
    let v_b = json_of(&b_b);
    let a_dup = v_a.get("duplicate") == Some(&Value::Bool(true));
    let b_dup = v_b.get("duplicate") == Some(&Value::Bool(true));
    assert_ne!(
        a_dup, b_dup,
        "exactly one concurrent caller must be duplicate: A={v_a} B={v_b}"
    );

    let (winner_hdrs, dup_body) = if a_dup { (&h_b, v_a) } else { (&h_a, v_b) };
    let winner_id = header_str(winner_hdrs, "x-mw-request-id");
    assert_eq!(
        dup_body["request_id"], winner_id,
        "duplicate must return winner id: {dup_body}"
    );
    assert_eq!(h.rec.prompts().len(), prompts_before + 1);
    assert_eq!(hit_count(&h).await, 1);
}
