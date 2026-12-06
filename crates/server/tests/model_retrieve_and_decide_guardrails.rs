//! Real-Postgres end-to-end tests for Wave 18:
//! - OpenAI `GET /v1/models/{model}` retrieval parity with `GET /v1/models` (model resources,
//!   route aliases, scope filtering, and uniform 404 on ungranted/missing/invalid IDs)
//! - App `POST /_mw/api/v1/models/{resource}/decide` input guardrails (pre-guardrail authorization,
//!   PII redaction across `input` and `context`, pre-redaction idempotency hashing, and prompt-
//!   injection blocking at zero paid cost).
//! - App decision output redaction and refusals after billing settles.

#[path = "model_retrieve_and_decide_guardrails/decide_guardrails.rs"]
mod decide_guardrails;
mod gp_support;

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Json, Router,
    body::{Body, Bytes, to_bytes},
    http::{Method, Request, StatusCode, header},
    routing::post,
};
use gp_support::{CSRF, Harness, json_of, setup};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

/// OpenAI-compatible SSE fixture returning a fixed decision and capturing requests.
async fn register_capturing_decide_mock(h: &Harness, result: &str) -> Arc<Mutex<Vec<Value>>> {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = seen.clone();
    let payload = json!({ "result": result }).to_string();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_c = seen_c.clone();
            let payload = payload.clone();
            async move {
                seen_c.lock().expect("lock").push(body);
                let chunk1 = json!({
                    "id": "chatcmpl-decide",
                    "object": "chat.completion.chunk",
                    "choices": [{ "index": 0, "delta": { "role": "assistant", "content": payload }, "finish_reason": null }]
                });
                let chunk2 = json!({
                    "id": "chatcmpl-decide",
                    "object": "chat.completion.chunk",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 14, "completion_tokens": 5, "total_tokens": 19 }
                });
                let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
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
    let (status, body) = h
        .admin(
            Method::POST,
            "/api/v1/admin/connections",
            json!({
                "id": "decide-conn",
                "display_name": "Decision fixture",
                "protocol": "openai_compatible",
                "preset": "vllm",
                "base_url": format!("http://{addr}/v1"),
                "auth": { "kind": "none" },
                "allow_private_network": true,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    seen
}

async fn v1_get(h: &Harness, key: &str, path: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(header::HOST, &h.app_host)
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::empty())
        .expect("v1 get");
    let resp = h.router.clone().oneshot(req).await.expect("infallible");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    (status, json_of(&bytes))
}

async fn app_decide(h: &Harness, resource: &str, idem: &str, body: Value) -> (StatusCode, Value) {
    let (status, bytes) = app_decide_raw(h, resource, idem, body).await;
    (status, json_of(&bytes))
}

async fn app_decide_raw(h: &Harness, resource: &str, idem: &str, body: Value) -> (StatusCode, Bytes) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/_mw/api/v1/models/{resource}/decide"))
        .header(header::HOST, &h.app_host)
        .header(header::ORIGIN, format!("http://{}", h.app_host))
        .header("sec-fetch-site", "same-origin")
        .header(header::COOKIE, &h.app_cookie)
        .header("x-csrf-token", CSRF)
        .header("Idempotency-Key", idem)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("decide req");
    let resp = h.router.clone().oneshot(req).await.expect("infallible");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    (status, bytes)
}

#[tokio::test]
async fn v1_model_retrieve_and_decide_input_guardrails() {
    let h = setup().await;
    let seen = register_capturing_decide_mock(&h, "approve").await;

    for id in ["decide-ok", "decide-ungranted"] {
        let (rs, rv) = h
            .admin(
                Method::POST,
                "/api/v1/admin/resources",
                json!({
                    "id": id,
                    "kind": "model",
                    "display_name": id,
                    "config": {
                        "connection": "decide-conn",
                        "generate": { "model": id },
                        "decide": {
                            "model": id,
                            "output": { "kind": "label", "labels": ["approve", "reject"] }
                        },
                        "pricing": { "input_micros_per_mtok": 1000, "output_micros_per_mtok": 1000 }
                    }
                }),
            )
            .await;
        assert!(rs.is_success(), "{rs}: {rv}");
    }

    for g in [
        json!({ "type": "app_resource", "app_id": h.app_id, "resource_id": "decide-ok", "operation": "model.generate" }),
        json!({ "type": "user_resource", "principal_id": h.user_id, "resource_id": "decide-ok", "operation": "model.generate" }),
        json!({ "type": "app_resource", "app_id": h.app_id, "resource_id": "decide-ok", "operation": "model.decide" }),
        json!({ "type": "user_resource", "principal_id": h.user_id, "resource_id": "decide-ok", "operation": "model.decide" }),
    ] {
        let (gs, gv) = h.admin(Method::POST, "/api/v1/admin/grants", g).await;
        assert!(gs.is_success(), "{gs}: {gv}");
    }

    let (rts, rtv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/routes",
            json!({
                "id": "primary-route",
                "display_name": "Primary Route",
                "app_id": h.app_id,
                "strategy": "failover",
                "targets": [{ "resource_id": "decide-ok", "weight": 100 }]
            }),
        )
        .await;
    assert_eq!(rts, StatusCode::CREATED, "{rtv}");

    let (k1s, k1v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            json!({
                "name": "gen-key",
                "app_id": h.app_id,
                "principal_id": h.user_id,
                "scopes": ["model.generate"]
            }),
        )
        .await;
    assert_eq!(k1s, StatusCode::CREATED, "{k1v}");
    let gen_key = k1v["token"].as_str().expect("token").to_owned();

    let (k2s, k2v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            json!({
                "name": "embed-only-key",
                "app_id": h.app_id,
                "principal_id": h.user_id,
                "scopes": ["model.embed"]
            }),
        )
        .await;
    assert_eq!(k2s, StatusCode::CREATED, "{k2v}");
    let embed_only_key = k2v["token"].as_str().expect("token").to_owned();

    // 1. GET /v1/models/{model} retrieves granted models and route aliases, and returns uniform 404 otherwise.
    let (s_mod, v_mod) = v1_get(&h, &gen_key, "/v1/models/decide-ok").await;
    assert_eq!(s_mod, StatusCode::OK, "{v_mod}");
    assert_eq!(v_mod["id"], "decide-ok");
    assert_eq!(v_mod["object"], "model");
    assert_eq!(v_mod["owned_by"], "kurokeep");

    let (s_route, v_route) = v1_get(&h, &gen_key, "/v1/models/primary-route").await;
    assert_eq!(s_route, StatusCode::OK, "{v_route}");
    assert_eq!(v_route["id"], "primary-route");
    assert_eq!(v_route["object"], "model");
    assert_eq!(v_route["owned_by"], "kurokeep-route");
    assert_eq!(v_route["route_strategy"], "failover");

    let (s_missing, v_missing) = v1_get(&h, &gen_key, "/v1/models/does-not-exist").await;
    assert_eq!(s_missing, StatusCode::NOT_FOUND, "{v_missing}");
    assert_eq!(v_missing["error"]["type"], "invalid_request_error");
    assert_eq!(v_missing["error"]["code"], "not_found");

    for (key, path) in [
        (&gen_key, "/v1/models/decide-ungranted"),
        (&gen_key, "/v1/models/bad%20id"),
        (&gen_key, "/v1/models/%FF"),
        (&embed_only_key, "/v1/models/decide-ok"),
        (&embed_only_key, "/v1/models/primary-route"),
    ] {
        let (s, v) = v1_get(&h, key, path).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{path}: {v}");
        assert_eq!(v, v_missing, "{path} must match unknown-ID 404 body verbatim");
    }

    // Stale grant: when a granted model's current revision drops `generate`, both list and
    // retrieve exclude it for a `model.generate`-only key.
    let (sg_s, sg_v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            json!({
                "id": "stale-cap-model",
                "kind": "model",
                "display_name": "Stale Cap Model",
                "config": {
                    "connection": "decide-conn",
                    "generate": { "model": "stale-cap-model" },
                    "pricing": { "input_micros_per_mtok": 1000, "output_micros_per_mtok": 1000 }
                }
            }),
        )
        .await;
    assert!(sg_s.is_success(), "{sg_s}: {sg_v}");
    for g in [
        json!({ "type": "app_resource", "app_id": h.app_id, "resource_id": "stale-cap-model", "operation": "model.generate" }),
        json!({ "type": "user_resource", "principal_id": h.user_id, "resource_id": "stale-cap-model", "operation": "model.generate" }),
    ] {
        let (gs, gv) = h.admin(Method::POST, "/api/v1/admin/grants", g).await;
        assert!(gs.is_success(), "{gs}: {gv}");
    }
    // Revise stale-cap-model to embed-only while leaving the model.generate grants intact.
    let (up_s, up_v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources/stale-cap-model/revisions",
            json!({
                "config": {
                    "connection": "decide-conn",
                    "embed": { "model": "stale-cap-embed", "version": "1", "dimensions": 4 },
                    "pricing": { "input_micros_per_mtok": 1000, "output_micros_per_mtok": 0 }
                }
            }),
        )
        .await;
    assert!(up_s.is_success(), "{up_s}: {up_v}");
    let (list_s, list_v) = v1_get(&h, &gen_key, "/v1/models").await;
    assert_eq!(list_s, StatusCode::OK, "{list_v}");
    assert!(
        !list_v["data"]
            .as_array()
            .expect("data")
            .iter()
            .any(|m| m["id"] == "stale-cap-model"),
        "stale-grant model must not appear in /v1/models: {list_v}"
    );
    let (stale_get_s, stale_get_v) = v1_get(&h, &gen_key, "/v1/models/stale-cap-model").await;
    assert_eq!(stale_get_s, StatusCode::NOT_FOUND, "{stale_get_v}");
    assert_eq!(stale_get_v, v_missing);

    decide_guardrails::assert_decide_guardrails(h, seen).await;
}
