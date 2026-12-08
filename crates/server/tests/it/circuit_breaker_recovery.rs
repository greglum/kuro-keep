//! Integration tests for functional circuit-breaker recovery, epoch isolation, and half-open metrics.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::to_bytes,
    http::{HeaderMap, Method, StatusCode, header},
    routing::post,
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};
use tower::ServiceExt;

use crate::gp_support::{Harness, setup};

fn hdr<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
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

async fn spawn_oai_mock(healthy: bool) -> (std::net::SocketAddr, Arc<AtomicUsize>, JoinHandle<()>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let shared = Arc::clone(&hits);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let c = Arc::clone(&shared);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                if !healthy {
                    return axum::response::IntoResponse::into_response((
                        StatusCode::SERVICE_UNAVAILABLE,
                        "unavailable",
                    ));
                }
                let sse = concat!(
                    "data: {\"id\":\"cmpl-ok\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"cmpl-ok\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
                    "data: [DONE]\n\n"
                );
                axum::response::IntoResponse::into_response((
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    sse,
                ))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, hits, handle)
}

async fn spawn_barrier_broken_mock() -> (
    std::net::SocketAddr,
    Arc<AtomicUsize>,
    watch::Receiver<usize>,
    watch::Sender<bool>,
    JoinHandle<()>,
) {
    let hits = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = watch::channel(0usize);
    let (release_tx, release_rx) = watch::channel(false);
    let shared_hits = Arc::clone(&hits);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let c = Arc::clone(&shared_hits);
            let entered_tx = entered_tx.clone();
            let mut rx = release_rx.clone();
            async move {
                let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = entered_tx.send(n);
                let _ = rx.wait_for(|open| *open).await;
                (StatusCode::SERVICE_UNAVAILABLE, "delayed unavailable")
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, hits, entered_rx, release_tx, handle)
}

async fn assert_state(h: &Harness, route: &str, res: &str, want: &str, check_zero_failures: bool) {
    let (_, rv) = h.admin(Method::GET, "/api/v1/admin/routes", Value::Null).await;
    let th = target_health(&rv, route, res);
    assert_eq!(th["state"], want);
    if check_zero_failures {
        assert_eq!(th["consecutive_failures"], 0);
    }
}

async fn assert_chat_target(h: &Harness, route: &str, msg: &str, target: &str) {
    let (s, hdrs, body) = post_chat(h, route, msg).await;
    assert_eq!(s, StatusCode::OK, "{msg}: {body}");
    assert_eq!(hdr(&hdrs, "x-kurokeep-target"), Some(target));
}

async fn admin_metrics(h: &Harness) -> String {
    let req = h.req(
        Method::GET,
        &h.mgmt_host,
        "/api/v1/admin/metrics",
        &[("cookie", h.op_cookie.as_str())],
        None,
    );
    let (s, b) = h.send(req).await;
    assert_eq!(s, StatusCode::OK);
    String::from_utf8(b).expect("utf8 metrics")
}

#[tokio::test]
async fn functional_updates_reset_open_circuit_and_metrics_expose_half_open() {
    let h = setup().await;
    let (b_addr, b_hits, b_srv) = spawn_oai_mock(false).await;
    let (g_addr, g_hits, g_srv) = spawn_oai_mock(true).await;
    let (bar_addr, bar_hits, mut bar_entered, bar_release, bar_srv) = spawn_barrier_broken_mock().await;
    let (b_url, g_url, bar_url) = (
        format!("http://{b_addr}/v1"),
        format!("http://{g_addr}/v1"),
        format!("http://{bar_addr}/v1"),
    );

    for (cid, url) in [
        ("cb-c-prim", &b_url),
        ("cb-c-bad", &b_url),
        ("cb-c-ok", &g_url),
        ("cb-c-bar", &bar_url),
    ] {
        let body = json!({
            "id": cid, "display_name": cid, "protocol": "openai_compatible", "preset": "vllm",
            "base_url": url, "auth": { "kind": "none" }, "allow_private_network": true
        });
        let (s, v) = h.admin(Method::POST, "/api/v1/admin/connections", body).await;
        assert_eq!(s, StatusCode::CREATED, "{cid}: {v}");
    }

    let primary = "cb-res-primary";
    let cfg = |conn: &str| {
        json!({
            "connection": conn, "generate": { "model": "vllm-test" },
            "pricing": { "input_micros_per_mtok": 1000, "output_micros_per_mtok": 1000 }
        })
    };
    let (ms, mv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            json!({ "id": primary, "kind": "model", "display_name": "Primary", "config": cfg("cb-c-prim") }),
        )
        .await;
    assert_eq!(ms, StatusCode::CREATED, "res: {mv}");
    sqlx::query(
        "INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1, $2, 'model.generate')",
    )
    .bind(&h.app_id)
    .bind(primary)
    .execute(&h.db)
    .await
    .expect("app grant");
    sqlx::query("INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.generate')")
        .bind(h.user_id)
        .bind(primary)
        .execute(&h.db)
        .await
        .expect("user grant");

    let route = "cb-route-recovery";
    let (rs, rv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/routes",
            json!({
                "id": route, "display_name": "Recovery", "app_id": h.app_id, "strategy": "failover",
                "targets": [{ "resource_id": primary, "weight": 100 }, { "resource_id": h.model_id, "weight": 100 }]
            }),
        )
        .await;
    assert_eq!(rs, StatusCode::CREATED, "route: {rv}");

    // 1. Trip primary with 3 upstream 503s and confirm fallback skips primary while open.
    for i in 1..=3 {
        let _ = post_chat(&h, route, &format!("trip-{i}")).await;
    }
    assert_eq!(b_hits.load(Ordering::SeqCst), 3);
    assert_state(&h, route, primary, "open", false).await;
    assert_chat_target(&h, route, "fallback-open", &h.model_id).await;
    assert_eq!(b_hits.load(Ordering::SeqCst), 3);

    // 2. Metadata-only, no-op enabled, unchanged base_url, and identical revision edits keep open.
    for (path, body) in [
        (
            format!("/api/v1/admin/resources/{primary}"),
            json!({ "display_name": "P2" }),
        ),
        (
            format!("/api/v1/admin/resources/{primary}"),
            json!({ "enabled": true }),
        ),
        (
            "/api/v1/admin/connections/cb-c-prim".to_owned(),
            json!({ "display_name": "C2" }),
        ),
        (
            "/api/v1/admin/connections/cb-c-prim".to_owned(),
            json!({ "enabled": true }),
        ),
        (
            "/api/v1/admin/connections/cb-c-prim".to_owned(),
            json!({ "base_url": b_url }),
        ),
        (
            "/api/v1/admin/connections/cb-c-prim".to_owned(),
            json!({ "base_url": format!("{b_url}/") }),
        ),
    ] {
        let (ps, pv) = h.admin(Method::PATCH, &path, body).await;
        assert_eq!(ps, StatusCode::OK, "patch {path}: {pv}");
        assert_state(&h, route, primary, "open", false).await;
    }
    let rev_path = format!("/api/v1/admin/resources/{primary}/revisions");
    let (ns, nv) = h
        .admin(Method::POST, &rev_path, json!({ "config": cfg("cb-c-prim") }))
        .await;
    assert_eq!(ns, StatusCode::CREATED, "noop rev: {nv}");
    assert_state(&h, route, primary, "open", false).await;

    // 3. Functional connection base_url edit immediately resets circuit and restores primary.
    let (ps, pv) = h
        .admin(
            Method::PATCH,
            "/api/v1/admin/connections/cb-c-prim",
            json!({ "base_url": g_url }),
        )
        .await;
    assert_eq!(ps, StatusCode::OK, "patch url: {pv}");
    assert_state(&h, route, primary, "closed", true).await;
    assert_chat_target(&h, route, "restored-conn", primary).await;
    assert_eq!(g_hits.load(Ordering::SeqCst), 1);

    // 4. Functional resource revision resets open circuit immediately and restores primary.
    let (vs1, vv1) = h
        .admin(Method::POST, &rev_path, json!({ "config": cfg("cb-c-bad") }))
        .await;
    assert_eq!(vs1, StatusCode::CREATED, "rev bad: {vv1}");
    for i in 1..=3 {
        let _ = post_chat(&h, route, &format!("retrip-{i}")).await;
    }
    assert_eq!(b_hits.load(Ordering::SeqCst), 6);
    assert_state(&h, route, primary, "open", false).await;

    let (vs2, vv2) = h
        .admin(Method::POST, &rev_path, json!({ "config": cfg("cb-c-ok") }))
        .await;
    assert_eq!(vs2, StatusCode::CREATED, "rev ok: {vv2}");
    assert_state(&h, route, primary, "closed", true).await;
    assert_chat_target(&h, route, "restored-rev", primary).await;
    assert_eq!(g_hits.load(Ordering::SeqCst), 2);

    // 5. Delayed failures from requests started before a reset cannot reopen the updated target.
    let (vs3, vv3) = h
        .admin(Method::POST, &rev_path, json!({ "config": cfg("cb-c-bar") }))
        .await;
    assert_eq!(vs3, StatusCode::CREATED, "rev bar: {vv3}");
    let mut inflight = Vec::new();
    let auth = format!("Bearer {}", h.token);
    for i in 1..=3 {
        let req = h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", auth.as_str())],
            Some(json!({ "model": route, "messages": [{ "role": "user", "content": format!("bar-{i}") }], "max_tokens": 8 })),
        );
        let router = h.router.clone();
        inflight.push(tokio::spawn(async move {
            router.oneshot(req).await.expect("infallible")
        }));
    }
    tokio::time::timeout(Duration::from_secs(5), bar_entered.wait_for(|&n| n == 3))
        .await
        .expect("barrier entered timeout")
        .expect("barrier watch");

    let (ps2, pv2) = h
        .admin(
            Method::PATCH,
            "/api/v1/admin/connections/cb-c-bar",
            json!({ "base_url": g_url }),
        )
        .await;
    assert_eq!(ps2, StatusCode::OK, "patch bar url: {pv2}");
    bar_release.send_replace(true);
    for task in inflight {
        let _ = task.await.expect("join inflight");
    }
    assert_eq!(bar_hits.load(Ordering::SeqCst), 3);
    assert_state(&h, route, primary, "closed", true).await;
    assert_chat_target(&h, route, "post-inflight-ok", primary).await;
    assert_eq!(g_hits.load(Ordering::SeqCst), 3);

    // 6. Prometheus exposes kurokeep_target_circuit_half_open=1 only while half_open.
    h.res_handle.trip_half_open_for_test(primary);
    let m1 = admin_metrics(&h).await;
    assert!(m1.contains("# TYPE kurokeep_target_circuit_half_open gauge\n"));
    assert!(m1.contains(&format!(
        "kurokeep_target_circuit_open{{resource_id=\"{primary}\"}} 0\n"
    )));
    assert!(m1.contains(&format!(
        "kurokeep_target_circuit_half_open{{resource_id=\"{primary}\"}} 1\n"
    )));

    assert_chat_target(&h, route, "close-half-open", primary).await;
    assert_eq!(g_hits.load(Ordering::SeqCst), 4);
    let m2 = admin_metrics(&h).await;
    assert!(!m2.contains(&format!(
        "kurokeep_target_circuit_half_open{{resource_id=\"{primary}\"}}"
    )));

    b_srv.abort();
    g_srv.abort();
    bar_srv.abort();
}
