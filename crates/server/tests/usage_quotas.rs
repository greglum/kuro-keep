//! End-to-end integration tests for Wave 2 usage quotas & cache/reasoning pricing:
//! per-key sliding TPM limits, per-principal monthly app budgets, cache/reasoning settled cost vs
//! worst-case reservation, and Prometheus `kurokeep_budget_utilization_ratio` gauges.

mod gp_support;

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    body::to_bytes,
    http::{Method, StatusCode, header},
    routing::post,
};
use gp_support::{Harness, json_of, setup};
use serde_json::{Value, json};
use sqlx::types::Uuid;
use tokio::net::TcpListener;
use tower::ServiceExt;

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("unix epoch")
        .as_secs() as i64
}

async fn send_with_headers(
    h: &Harness,
    req: axum::http::Request<axum::body::Body>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let resp = h.router.clone().oneshot(req).await.expect("infallible");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 1 << 22).await.expect("body");
    (status, headers, bytes.to_vec())
}

/// Spawn a minimal OpenAI SSE server that returns fixed cache-read and reasoning usage counts.
async fn spawn_cached_openai_mock() -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let sse = concat!(
                "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"cached ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":500,\"prompt_tokens_details\":{\"cached_tokens\":800},\"completion_tokens_details\":{\"reasoning_tokens\":200}}}\n\n",
                "data: [DONE]\n\n"
            );
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/event-stream")],
                sse,
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

#[tokio::test]
async fn tpm_limits_principal_budgets_cache_pricing_and_utilization_metrics() {
    let h = setup().await;

    // 1. Per-key TPM limit: single request exceeding cap -> 400; burst -> 429 + Retry-After;
    //    duplicate Idempotency-Key does not consume additional TPM tokens.
    let (ks, kv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            json!({
                "name": "tpm-key",
                "app_id": h.app_id,
                "principal_id": h.user_id,
                "tpm_limit": 50
            }),
        )
        .await;
    assert_eq!(ks, StatusCode::CREATED, "tpm key: {kv}");
    assert_eq!(kv["tpm_limit"], 50);
    let tpm_auth = format!("Bearer {}", kv["token"].as_str().expect("token"));

    // Single request estimating > 50 tokens fails with 400 validation_failed (max_tokens).
    let (s, _, b) = send_with_headers(
        &h,
        h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &tpm_auth)],
            Some(json!({
                "model": h.model_id,
                "messages": [{ "role": "user", "content": "hi" }],
                "max_tokens": 60
            })),
        ),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::BAD_REQUEST,
        "exceeds cap: {}",
        String::from_utf8_lossy(&b)
    );
    let v = json_of(&b);
    assert_eq!(v["error"]["code"], "validation_failed");
    assert_eq!(v["error"]["param"], "max_tokens");

    // Request estimating ~30 tokens succeeds with explicit Idempotency-Key.
    let idem = format!("v1.{}.tpmreplaykey123456", now_unix());
    let small_body = json!({
        "model": h.model_id,
        "messages": [{ "role": "user", "content": "hi" }],
        "max_tokens": 20
    });
    let (s, _, b) = send_with_headers(
        &h,
        h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &tpm_auth), ("idempotency-key", &idem)],
            Some(small_body.clone()),
        ),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "first tpm call: {}",
        String::from_utf8_lossy(&b)
    );

    // Replaying the same Idempotency-Key returns duplicate without spending more TPM.
    let (s, _, b) = send_with_headers(
        &h,
        h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &tpm_auth), ("idempotency-key", &idem)],
            Some(small_body.clone()),
        ),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "duplicate replay: {}",
        String::from_utf8_lossy(&b)
    );
    assert_eq!(json_of(&b)["duplicate"], true);

    // Second distinct call (~28 tokens) pushes over the 50-token bucket -> 429 + Retry-After.
    let (s, hdrs, b) = send_with_headers(
        &h,
        h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &tpm_auth)],
            Some(small_body.clone()),
        ),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::TOO_MANY_REQUESTS,
        "tpm exhausted: {}",
        String::from_utf8_lossy(&b)
    );
    assert!(
        hdrs.get(header::RETRY_AFTER).is_some(),
        "missing Retry-After header"
    );
    let v = json_of(&b);
    assert_eq!(v["error"]["code"], "rate_limit_exceeded");
    assert_eq!(v["error"]["type"], "rate_limit_error");

    // 2. Per-principal monthly budget isolates User A while User B on the same app still works.
    let user_b = Uuid::new_v4();
    sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, 'http://localhost:9090', $2, false)")
        .bind(user_b)
        .bind(format!("sub-{user_b}"))
        .execute(&h.db)
        .await
        .expect("user b");
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(user_b)
        .bind(&h.app_id)
        .execute(&h.db)
        .await
        .expect("user b app");
    sqlx::query("INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.generate')")
        .bind(user_b)
        .bind(&h.model_id)
        .execute(&h.db)
        .await
        .expect("user b grant");
    let (ks, kv_b) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            json!({ "name": "user-b-key", "app_id": h.app_id, "principal_id": user_b }),
        )
        .await;
    assert_eq!(ks, StatusCode::CREATED, "user b key: {kv_b}");
    let auth_b = format!("Bearer {}", kv_b["token"].as_str().expect("token b"));

    // Cap User A to 1 token/month.
    let (ps, pv) = h
        .admin(
            Method::PUT,
            &format!("/api/v1/admin/budgets/{}/principals/{}", h.app_id, h.user_id),
            json!({ "token_limit": 1, "cost_limit_micros": 100_000 }),
        )
        .await;
    assert_eq!(ps, StatusCode::OK, "put principal budget: {pv}");

    // List endpoint includes User A with their settled usage so far.
    let (ls, lv) = h
        .admin(
            Method::GET,
            &format!("/api/v1/admin/budgets/{}/principals", h.app_id),
            Value::Null,
        )
        .await;
    assert_eq!(ls, StatusCode::OK, "list principal budgets: {lv}");
    let items = lv["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["principal_id"], h.user_id.to_string());
    assert!(items[0]["settled_tokens"].as_i64().unwrap_or(0) > 0);

    // User A is now refused with 429 allowance_exhausted while User B succeeds.
    let (s_a, b_a) = h.chat(small_body.clone()).await;
    assert_eq!(
        s_a,
        StatusCode::TOO_MANY_REQUESTS,
        "user A blocked: {}",
        String::from_utf8_lossy(&b_a)
    );
    assert_eq!(json_of(&b_a)["error"]["code"], "allowance_exhausted");

    let (s_b, _, b_b) = send_with_headers(
        &h,
        h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth_b)],
            Some(small_body.clone()),
        ),
    )
    .await;
    assert_eq!(
        s_b,
        StatusCode::OK,
        "user B unaffected: {}",
        String::from_utf8_lossy(&b_b)
    );

    // Delete User A's override -> User A succeeds again, and audit records both changes.
    let (ds, dv) = h
        .admin(
            Method::DELETE,
            &format!("/api/v1/admin/budgets/{}/principals/{}", h.app_id, h.user_id),
            Value::Null,
        )
        .await;
    assert_eq!(ds, StatusCode::OK, "delete principal budget: {dv}");
    let (s_a2, b_a2) = h.chat(small_body.clone()).await;
    assert_eq!(
        s_a2,
        StatusCode::OK,
        "user A restored: {}",
        String::from_utf8_lossy(&b_a2)
    );

    let (as_, av) = h
        .admin(
            Method::GET,
            "/api/v1/admin/audit?target_kind=principal_budget",
            Value::Null,
        )
        .await;
    assert_eq!(as_, StatusCode::OK, "audit: {av}");
    let actions: Vec<&str> = av["items"]
        .as_array()
        .expect("audit items")
        .iter()
        .filter_map(|i| i["action"].as_str())
        .collect();
    assert!(actions.contains(&"principal_budget.update"), "{actions:?}");
    assert!(actions.contains(&"principal_budget.delete"), "{actions:?}");

    // 3. Cache & reasoning token pricing end-to-end against mock OpenAI SSE server.
    let mock_base = spawn_cached_openai_mock().await;
    let tag = &Uuid::new_v4().simple().to_string()[..8];
    let conn_id = format!("cache-conn-{tag}");
    let (cs, cv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/connections",
            json!({
                "id": conn_id,
                "display_name": "Cache Mock",
                "protocol": "openai_compatible",
                "preset": "vllm",
                "base_url": mock_base,
                "auth": { "kind": "none" },
                "allow_private_network": true
            }),
        )
        .await;
    assert_eq!(cs, StatusCode::CREATED, "connection: {cv}");

    let cache_model = format!("cache-mod-{tag}");
    let (ms, mv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            json!({
                "id": cache_model,
                "kind": "model",
                "display_name": "Cached Model",
                "config": {
                    "connection": conn_id,
                    "generate": { "model": "gpt-cache-test" },
                    "pricing": {
                        "input_micros_per_mtok": 10_000_000,
                        "output_micros_per_mtok": 20_000_000,
                        "cache_read_micros_per_mtok": 1_000_000,
                        "cache_write_micros_per_mtok": 12_500_000,
                        "reasoning_micros_per_mtok": 30_000_000
                    }
                }
            }),
        )
        .await;
    assert_eq!(ms, StatusCode::CREATED, "cache model: {mv}");
    sqlx::query(
        "INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1, $2, 'model.generate')",
    )
    .bind(&h.app_id)
    .bind(&cache_model)
    .execute(&h.db)
    .await
    .expect("app grant cache model");
    sqlx::query("INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.generate')")
        .bind(h.user_id)
        .bind(&cache_model)
        .execute(&h.db)
        .await
        .expect("user grant cache model");

    let (s_c, b_c) = h
        .chat(json!({
            "model": cache_model,
            "messages": [{ "role": "user", "content": "hello cached" }],
            "max_tokens": 500
        }))
        .await;
    assert_eq!(
        s_c,
        StatusCode::OK,
        "cache chat: {}",
        String::from_utf8_lossy(&b_c)
    );
    let settled_cost: i64 = sqlx::query_scalar(
        "SELECT cost_micros FROM paid_operations WHERE resource_id = $1 AND state = 'settled' ORDER BY reserved_at DESC LIMIT 1",
    )
    .bind(&cache_model)
    .fetch_one(&h.db)
    .await
    .expect("settled cost");
    // 200 uncached in ($10/M) = 2000 + 800 cache_read ($1/M) = 800
    // + 300 standard out ($20/M) = 6000 + 200 reasoning ($30/M) = 6000 => 14,800 micros.
    assert_eq!(settled_cost, 14_800);

    // Worst-case reservation holds at max rates (cache_write=12.5/M, reasoning=30/M):
    // 1000 max_tokens * $30/M = 30,000 micros > 25,000 cap (even though base $20/M would be 20,000).
    let (ps2, _) = h
        .admin(
            Method::PUT,
            &format!("/api/v1/admin/budgets/{}/principals/{}", h.app_id, h.user_id),
            json!({ "token_limit": 100_000, "cost_limit_micros": settled_cost + 25_000 }),
        )
        .await;
    assert_eq!(ps2, StatusCode::OK);
    let (s_tight, b_tight) = h
        .chat(json!({
            "model": cache_model,
            "messages": [{ "role": "user", "content": "hi" }],
            "max_tokens": 1000
        }))
        .await;
    assert_eq!(
        s_tight,
        StatusCode::TOO_MANY_REQUESTS,
        "conservative reservation should block: {}",
        String::from_utf8_lossy(&b_tight)
    );

    // Reconciling an unresolved operation on a specialized-rate model without cost_micros fails
    // closed (422 /cost_micros), and succeeds when explicit cost_micros is provided.
    let unres_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, resource_revision, operation, outcome)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', 'upstream_failed')",
    )
    .bind(unres_id)
    .bind(&h.app_id)
    .bind(h.user_id)
    .bind(&cache_model)
    .execute(&h.db)
    .await
    .expect("unresolved request row");
    sqlx::query(
        "INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state, est_tokens, est_cost_micros, unresolved_reason)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', date_trunc('month', now() at time zone 'utc')::date, 'unresolved', 1000, 30000, 'provider_error')",
    )
    .bind(unres_id)
    .bind(&h.app_id)
    .bind(h.user_id)
    .bind(&cache_model)
    .execute(&h.db)
    .await
    .expect("unresolved paid_op");
    let (rs_no_cost, rv_no_cost) = h
        .admin(
            Method::POST,
            &format!("/api/v1/admin/operations/{unres_id}/reconcile"),
            json!({ "to": "settled", "reason": "provider invoice check", "input_tokens": 1000, "output_tokens": 500 }),
        )
        .await;
    assert_eq!(
        rs_no_cost,
        StatusCode::UNPROCESSABLE_ENTITY,
        "reconcile without cost: {rv_no_cost}"
    );
    assert_eq!(rv_no_cost["error"]["field"], "/cost_micros");
    let (rs_with_cost, rv_with_cost) = h
        .admin(
            Method::POST,
            &format!("/api/v1/admin/operations/{unres_id}/reconcile"),
            json!({ "to": "settled", "reason": "provider invoice check", "input_tokens": 1000, "output_tokens": 500, "cost_micros": 14_800 }),
        )
        .await;
    assert_eq!(
        rs_with_cost,
        StatusCode::OK,
        "reconcile with explicit cost: {rv_with_cost}"
    );

    // 4. Prometheus metrics export kurokeep_budget_utilization_ratio for tokens and cost.
    let (ms, mb) = h
        .send(h.req(
            Method::GET,
            &h.mgmt_host,
            "/api/v1/admin/metrics",
            &[("cookie", &h.op_cookie)],
            None,
        ))
        .await;
    assert_eq!(ms, StatusCode::OK);
    let metrics = String::from_utf8(mb).expect("utf8 metrics");
    assert!(
        metrics.contains("# TYPE kurokeep_budget_utilization_ratio gauge"),
        "{metrics}"
    );
    assert!(
        metrics.contains(&format!(
            "kurokeep_budget_utilization_ratio{{app_id=\"{}\",metric=\"tokens\"}}",
            h.app_id
        )),
        "{metrics}"
    );
    assert!(
        metrics.contains(&format!(
            "kurokeep_budget_utilization_ratio{{app_id=\"{}\",metric=\"cost\"}}",
            h.app_id
        )),
        "{metrics}"
    );
}
