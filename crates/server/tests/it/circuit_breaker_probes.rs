//! Integration tests for circuit breaker 4xx/5xx fault classification, preflight
//! preservation in half-open state, and concurrent half-open probe ownership.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::to_bytes,
    extract::State as AxumState,
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
    routing::post as axum_post,
};
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};
use tower::ServiceExt;

use crate::gp_support::{Harness, setup};

struct MockUpstream {
    status: AtomicU16,
    hits: AtomicUsize,
    entered_tx: Mutex<Option<oneshot::Sender<()>>>,
    gate_tx: watch::Sender<bool>,
    gate_rx: watch::Receiver<bool>,
}

async fn mock_generate(AxumState(mock): AxumState<Arc<MockUpstream>>) -> axum::response::Response {
    mock.hits.fetch_add(1, Ordering::SeqCst);
    let entered = mock.entered_tx.lock().expect("mock entered lock").take();
    if let Some(tx) = entered {
        let _ = tx.send(());
        let mut rx = mock.gate_rx.clone();
        let _ = rx.wait_for(|open| *open).await;
    }
    let code = mock.status.load(Ordering::SeqCst);
    if code != 200 {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
        return (status, "mock error").into_response();
    }
    let body = concat!(
        "{\"type\":\"delta\",\"text\":\"primary ok\"}\n",
        "{\"type\":\"usage\",\"input_tokens\":4,\"output_tokens\":2}\n",
        "{\"type\":\"done\"}\n"
    );
    (StatusCode::OK, [("content-type", "application/x-ndjson")], body).into_response()
}

fn hdr<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

async fn post_chat(h: &Harness, route: &str, content: &str) -> (StatusCode, HeaderMap, Value) {
    let auth = format!("Bearer {}", h.token);
    let body = json!({
        "model": route,
        "messages": [{ "role": "user", "content": content }],
        "max_tokens": 8
    });
    let req = h.req(
        Method::POST,
        &h.app_host,
        "/v1/chat/completions",
        &[("authorization", auth.as_str())],
        Some(body),
    );
    let resp = h.router.clone().oneshot(req).await.expect("infallible");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

fn target_health<'a>(page: &'a Value, route: &str, resource: &str) -> &'a Value {
    let items = page["items"].as_array().expect("items");
    let route = items.iter().find(|item| item["id"] == route).expect("route");
    let targets = route["targets"].as_array().expect("targets");
    let target = targets
        .iter()
        .find(|t| t["resource_id"] == resource)
        .expect("target");
    &target["target_health"]
}

#[tokio::test]
async fn circuit_breaker_fault_classification_preflight_preservation_and_single_probe() {
    let (gate_tx, gate_rx) = watch::channel(true);
    let mock = Arc::new(MockUpstream {
        status: AtomicU16::new(400),
        hits: AtomicUsize::new(0),
        entered_tx: Mutex::new(None),
        gate_tx,
        gate_rx,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn({
        let mock = Arc::clone(&mock);
        async move {
            let app = Router::new()
                .route("/v1/generate", axum_post(mock_generate))
                .with_state(mock);
            let _ = axum::serve(listener, app).await;
        }
    });

    let h = setup().await;
    let primary = "probe-primary";
    let (ms, mv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            json!({
                "id": primary,
                "kind": "model",
                "display_name": "Probe primary",
                "config": {
                    "provider": "http_fixture",
                    "endpoint": format!("http://{addr}"),
                    "generate": { "model": "mock" },
                    "pricing": { "input_micros_per_mtok": 1, "output_micros_per_mtok": 1 }
                }
            }),
        )
        .await;
    assert_eq!(ms, StatusCode::CREATED, "{mv}");
    sqlx::query(
        "INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1, $2, 'model.generate')",
    )
    .bind(&h.app_id)
    .bind(primary)
    .execute(&h.db)
    .await
    .expect("app grant");
    sqlx::query(
        "INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.generate')",
    )
    .bind(h.user_id)
    .bind(primary)
    .execute(&h.db)
    .await
    .expect("user grant");

    let route = "breaker-probe-route";
    let (rs, rv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/routes",
            json!({
                "id": route,
                "display_name": "Breaker probe route",
                "app_id": h.app_id,
                "strategy": "failover",
                "targets": [
                    { "resource_id": primary, "weight": 1 },
                    { "resource_id": h.model_id, "weight": 1 }
                ],
                "enabled": true
            }),
        )
        .await;
    assert_eq!(rs, StatusCode::CREATED, "{rv}");

    // 1. Upstream HTTP 400 (caller fault) leaves circuit closed; HTTP 503 trips open and fails over.
    for n in 0..3 {
        let (s, _, v) = post_chat(&h, route, &format!("bad {n}")).await;
        assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    }
    assert_eq!(mock.hits.load(Ordering::SeqCst), 3);
    let (_, rv1) = h.admin(Method::GET, "/api/v1/admin/routes", Value::Null).await;
    let th1 = target_health(&rv1, route, primary);
    assert_eq!(th1["state"], "closed", "{th1}");
    assert_eq!(th1["consecutive_failures"], 0, "{th1}");
    assert_eq!(th1["total_failures"], 0, "{th1}");

    mock.status.store(503, Ordering::SeqCst);
    for n in 0..3 {
        let (s, _, v) = post_chat(&h, route, &format!("err {n}")).await;
        assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    }
    assert_eq!(mock.hits.load(Ordering::SeqCst), 6);
    let (_, rv2) = h.admin(Method::GET, "/api/v1/admin/routes", Value::Null).await;
    let th2 = target_health(&rv2, route, primary);
    assert_eq!(th2["state"], "open", "{th2}");
    assert_eq!(th2["consecutive_failures"], 3, "{th2}");
    assert_eq!(th2["total_failures"], 3, "{th2}");

    let (ok_open, h_open, v_open) = post_chat(&h, route, "failover when open").await;
    assert_eq!(ok_open, StatusCode::OK, "{v_open}");
    assert_eq!(hdr(&h_open, "x-kurokeep-target"), Some(h.model_id.as_str()));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 6);

    // 2. Preflight rejection during half_open must not burn the probe window for the next valid request.
    let (gs, gv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/guardrails",
            json!({
                "id": "half-open-block",
                "display_name": "Half open PII block",
                "app_id": h.app_id,
                "stage": "input",
                "action": "block",
                "priority": 10,
                "rules": [{ "kind": "pii", "kinds": ["ssn"] }]
            }),
        )
        .await;
    assert_eq!(gs, StatusCode::CREATED, "{gv}");
    mock.status.store(200, Ordering::SeqCst);
    h.res_handle.trip_half_open_for_test(primary);
    let (_, rv3) = h.admin(Method::GET, "/api/v1/admin/routes", Value::Null).await;
    assert_eq!(target_health(&rv3, route, primary)["state"], "half_open");

    let (blk_s, _, blk_v) = post_chat(&h, route, "SSN 123-45-6789").await;
    assert_eq!(blk_s, StatusCode::BAD_REQUEST, "{blk_v}");
    assert_eq!(mock.hits.load(Ordering::SeqCst), 6);

    let (prb_s, prb_h, prb_v) = post_chat(&h, route, "valid after preflight").await;
    assert_eq!(prb_s, StatusCode::OK, "{prb_v}");
    assert_eq!(hdr(&prb_h, "x-kurokeep-target"), Some(primary));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 7);
    let (_, rv4) = h.admin(Method::GET, "/api/v1/admin/routes", Value::Null).await;
    assert_eq!(target_health(&rv4, route, primary)["state"], "closed");
    assert_eq!(target_health(&rv4, route, primary)["consecutive_failures"], 0);

    // 2b. Caller HTTP 400 while holding an active half_open probe releases the probe immediately
    // without tripping open, allowing the very next valid request to reclaim and close.
    mock.status.store(400, Ordering::SeqCst);
    h.res_handle.trip_half_open_for_test(primary);
    let (h400_s, _, h400_v) = post_chat(&h, route, "caller 400 on probe").await;
    assert_eq!(h400_s, StatusCode::BAD_GATEWAY, "{h400_v}");
    assert_eq!(mock.hits.load(Ordering::SeqCst), 8);
    let (_, rv4b) = h.admin(Method::GET, "/api/v1/admin/routes", Value::Null).await;
    assert_eq!(target_health(&rv4b, route, primary)["state"], "half_open");

    mock.status.store(200, Ordering::SeqCst);
    let (reclaim_s, reclaim_h, reclaim_v) = post_chat(&h, route, "reclaim after 400").await;
    assert_eq!(reclaim_s, StatusCode::OK, "{reclaim_v}");
    assert_eq!(hdr(&reclaim_h, "x-kurokeep-target"), Some(primary));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 9);
    let (_, rv4c) = h.admin(Method::GET, "/api/v1/admin/routes", Value::Null).await;
    assert_eq!(target_health(&rv4c, route, primary)["state"], "closed");
    assert_eq!(target_health(&rv4c, route, primary)["consecutive_failures"], 0);

    // 3. Concurrent half_open callers do not double-probe: Busy routes to healthy fallback.
    h.res_handle.trip_half_open_for_test(primary);
    let (entered_tx, entered_rx) = oneshot::channel();
    mock.gate_tx.send_replace(false);
    *mock.entered_tx.lock().expect("mock entered lock") = Some(entered_tx);
    let auth = format!("Bearer {}", h.token);
    let req1 = h.req(
        Method::POST,
        &h.app_host,
        "/v1/chat/completions",
        &[("authorization", auth.as_str())],
        Some(json!({
            "model": route,
            "messages": [{ "role": "user", "content": "probe in flight" }],
            "max_tokens": 8
        })),
    );
    let router1 = h.router.clone();
    let req1_task = tokio::spawn(async move { router1.oneshot(req1).await.expect("infallible") });
    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("probe entered timeout")
        .expect("probe entered");

    let (c_s, c_h, c_v) = post_chat(&h, route, "concurrent caller").await;
    assert_eq!(c_s, StatusCode::OK, "{c_v}");
    assert_eq!(hdr(&c_h, "x-kurokeep-target"), Some(h.model_id.as_str()));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 10);

    mock.gate_tx.send_replace(true);
    let resp1 = req1_task.await.expect("join req1");
    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(hdr(resp1.headers(), "x-kurokeep-target"), Some(primary));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 10);
    let (_, rv5) = h.admin(Method::GET, "/api/v1/admin/routes", Value::Null).await;
    assert_eq!(target_health(&rv5, route, primary)["state"], "closed");
    assert_eq!(target_health(&rv5, route, primary)["consecutive_failures"], 0);
    server.abort();
}
