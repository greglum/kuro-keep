//! Lowest-latency routing, passive circuit bypass, sampling wire fields, count_tokens, and gateway headers.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    body::to_bytes,
    http::{HeaderMap, Method, StatusCode},
};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::gp_support::{Harness, setup};

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

fn hdr<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

async fn post(
    h: &Harness,
    path: &str,
    token: &str,
    body: Value,
    idem: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    let auth = format!("Bearer {token}");
    let mut pairs = vec![("authorization", auth.as_str())];
    if let Some(key) = idem {
        pairs.push(("idempotency-key", key));
    }
    let req = h.req(Method::POST, &h.app_host, path, &pairs, Some(body));
    let resp = h.router.clone().oneshot(req).await.expect("infallible");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn paid_count(h: &Harness) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM paid_operations WHERE app_id = $1")
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("paid count")
}

fn assert_gateway_headers(headers: &HeaderMap, target: &str, route: Option<&str>, rpm: &str) {
    let request_id = hdr(headers, "x-kurokeep-request-id").expect("request id");
    assert_eq!(request_id.len(), 36, "{request_id}");
    assert_eq!(hdr(headers, "x-kurokeep-target"), Some(target));
    assert_eq!(hdr(headers, "x-kurokeep-route"), route);
    assert_eq!(hdr(headers, "x-ratelimit-limit-requests"), Some(rpm));
    let remaining = hdr(headers, "x-ratelimit-remaining-requests").expect("remaining");
    let remaining: u32 = remaining.parse().expect("remaining number");
    let limit: u32 = rpm.parse().expect("limit");
    assert!(remaining < limit, "remaining {remaining} limit {limit}");
}

#[tokio::test]
async fn lowest_latency_sampling_count_tokens_and_gateway_headers() {
    let h = setup().await;
    let tag = h.model_id.trim_start_matches("gpt-gp-");
    let (ks, kv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            json!({
                "name": "rpm-wave",
                "app_id": h.app_id,
                "principal_id": h.user_id,
                "scopes": ["model.generate"],
                "rpm_limit": 30
            }),
        )
        .await;
    assert_eq!(ks, StatusCode::CREATED, "{kv}");
    let token = kv["token"].as_str().expect("token").to_owned();

    let chat = json!({
        "model": h.model_id,
        "messages": [{ "role": "user", "content": "hello headers" }],
        "max_tokens": 16
    });
    let (cs, ch, cv) = post(&h, "/v1/chat/completions", &token, chat, None).await;
    assert_eq!(cs, StatusCode::OK, "{cv}");
    assert_gateway_headers(&ch, &h.model_id, None, "30");

    let (ms, mh, mv) = post(
        &h,
        "/v1/messages",
        &token,
        json!({
            "model": h.model_id,
            "max_tokens": 16,
            "messages": [{ "role": "user", "content": "hello messages" }]
        }),
        None,
    )
    .await;
    assert_eq!(ms, StatusCode::OK, "{mv}");
    assert_gateway_headers(&mh, &h.model_id, None, "30");

    let (rs, rh, rv) = post(
        &h,
        "/v1/responses",
        &token,
        json!({ "model": h.model_id, "input": "hello responses", "max_output_tokens": 16 }),
        None,
    )
    .await;
    assert_eq!(rs, StatusCode::OK, "{rv}");
    assert_gateway_headers(&rh, &h.model_id, None, "30");

    let before = h.rec.prompts().len();
    let (ss, _, sv) = post(
        &h,
        "/v1/chat/completions",
        &token,
        json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "sample me" }],
            "max_tokens": 16,
            "temperature": 0.5,
            "top_p": 0.8,
            "stop": ["END"]
        }),
        None,
    )
    .await;
    assert_eq!(ss, StatusCode::OK, "{sv}");
    let sent = &h.rec.prompts()[before];
    assert_eq!(sent["temperature"], 0.5);
    assert_eq!(sent["top_p"], 0.8);
    assert_eq!(sent["stop"], json!(["END"]));

    let (bad_s, _, bad_v) = post(
        &h,
        "/v1/chat/completions",
        &token,
        json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": "nope" }],
            "temperature": 2.5
        }),
        None,
    )
    .await;
    assert_eq!(bad_s, StatusCode::BAD_REQUEST, "{bad_v}");
    assert_eq!(bad_v["error"]["param"], "temperature");

    let (bad_stop, _, bad_stop_v) = post(
        &h,
        "/v1/messages",
        &token,
        json!({
            "model": h.model_id,
            "max_tokens": 8,
            "messages": [{ "role": "user", "content": "nope" }],
            "stop_sequences": ["", "x"]
        }),
        None,
    )
    .await;
    assert_eq!(bad_stop, StatusCode::BAD_REQUEST, "{bad_stop_v}");

    let idem = format!("v1.{}.samplinghash0001", now_secs());
    let plain = json!({
        "model": h.model_id,
        "messages": [{ "role": "user", "content": "legacy hash" }],
        "max_tokens": 8
    });
    let prompts_before = h.rec.prompts().len();
    let (i1, _, v1) = post(&h, "/v1/chat/completions", &token, plain.clone(), Some(&idem)).await;
    assert_eq!(i1, StatusCode::OK, "{v1}");
    assert_eq!(h.rec.prompts().len(), prompts_before + 1);
    let (i2, _, v2) = post(&h, "/v1/chat/completions", &token, plain.clone(), Some(&idem)).await;
    assert_eq!(i2, StatusCode::OK, "{v2}");
    assert_eq!(
        h.rec.prompts().len(),
        prompts_before + 1,
        "unset sampling keeps the legacy hash"
    );
    let mut changed = plain.clone();
    changed["temperature"] = json!(0.2);
    let (i3, _, v3) = post(&h, "/v1/chat/completions", &token, changed, Some(&idem)).await;
    assert_eq!(i3, StatusCode::CONFLICT, "{v3}");
    assert_eq!(v3["error"]["code"], "idempotency_conflict");

    let paid_before = paid_count(&h).await;
    let (cts, cth, ctv) = post(
        &h,
        "/v1/messages/count_tokens",
        &token,
        json!({
            "model": h.model_id,
            "system": "Be brief",
            "messages": [{ "role": "user", "content": "count these tokens" }]
        }),
        None,
    )
    .await;
    assert_eq!(cts, StatusCode::OK, "{ctv}");
    assert!(ctv["input_tokens"].as_i64().unwrap_or(0) > 0, "{ctv}");
    assert_eq!(hdr(&cth, "x-kurokeep-request-id").map(str::len), Some(36));
    assert_eq!(hdr(&cth, "x-ratelimit-limit-requests"), Some("30"));
    assert!(hdr(&cth, "x-ratelimit-remaining-requests").is_some());
    assert_eq!(
        paid_count(&h).await,
        paid_before,
        "count_tokens writes no paid row"
    );
    assert_eq!(
        h.rec.prompts().len(),
        prompts_before + 1,
        "count_tokens makes no upstream call"
    );
    let (raw_s, _, raw_v) = post(
        &h,
        "/v1/messages/count_tokens",
        &token,
        json!({
            "model": h.model_id,
            "messages": [{ "role": "user", "content": { "$serde_json::private::RawValue": "1" } }]
        }),
        None,
    )
    .await;
    assert_eq!(raw_s, StatusCode::BAD_REQUEST, "{raw_v}");

    let dead = format!("dead-{tag}");
    let (ds, dv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            json!({
                "id": dead,
                "kind": "model",
                "display_name": "Dead model",
                "config": {
                    "provider": "http_fixture",
                    "endpoint": "http://127.0.0.1:1",
                    "generate": { "model": "dead" },
                    "pricing": { "input_micros_per_mtok": 1, "output_micros_per_mtok": 1 }
                }
            }),
        )
        .await;
    assert_eq!(ds, StatusCode::CREATED, "{dv}");
    sqlx::query(
        "INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1, $2, 'model.generate')",
    )
    .bind(&h.app_id)
    .bind(&dead)
    .execute(&h.db)
    .await
    .expect("app grant");
    sqlx::query(
        "INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.generate')",
    )
    .bind(h.user_id)
    .bind(&dead)
    .execute(&h.db)
    .await
    .expect("user grant");
    let route = format!("lat-{tag}");
    let (route_s, route_v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/routes",
            json!({
                "id": route,
                "display_name": "Lowest latency",
                "app_id": h.app_id,
                "strategy": "lowest_latency",
                "targets": [
                    { "resource_id": dead, "weight": 1 },
                    { "resource_id": h.model_id, "weight": 1 }
                ],
                "enabled": true
            }),
        )
        .await;
    assert_eq!(route_s, StatusCode::CREATED, "{route_v}");

    for n in 0..3 {
        let (s, headers, v) = post(
            &h,
            "/v1/chat/completions",
            &token,
            json!({
                "model": route,
                "messages": [{ "role": "user", "content": format!("trip {n}") }],
                "max_tokens": 8
            }),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(hdr(&headers, "x-kurokeep-route"), Some(route.as_str()));
        assert_eq!(hdr(&headers, "x-kurokeep-target"), Some(h.model_id.as_str()));
    }
    let (ls, lv) = h.admin(Method::GET, "/api/v1/admin/routes", Value::Null).await;
    assert_eq!(ls, StatusCode::OK, "{lv}");
    let health = target_health(&lv, &route, &dead);
    assert_eq!(health["state"], "open", "{health}");
    assert_eq!(health["consecutive_failures"], 3, "{health}");
    let (s4, h4, v4) = post(
        &h,
        "/v1/chat/completions",
        &token,
        json!({
            "model": route,
            "messages": [{ "role": "user", "content": "bypass open circuit" }],
            "max_tokens": 8
        }),
        None,
    )
    .await;
    assert_eq!(s4, StatusCode::OK, "{v4}");
    assert_eq!(hdr(&h4, "x-kurokeep-target"), Some(h.model_id.as_str()));
    let (ls2, lv2) = h.admin(Method::GET, "/api/v1/admin/routes", Value::Null).await;
    assert_eq!(ls2, StatusCode::OK, "{lv2}");
    let health = target_health(&lv2, &route, &dead);
    assert_eq!(
        health["consecutive_failures"], 3,
        "open target was not called: {health}"
    );
    assert_eq!(health["state"], "open");

    let (k1s, k1v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            json!({
                "name": "rpm-one",
                "app_id": h.app_id,
                "principal_id": h.user_id,
                "scopes": ["model.generate"],
                "rpm_limit": 1
            }),
        )
        .await;
    assert_eq!(k1s, StatusCode::CREATED, "{k1v}");
    let one_tok = k1v["token"].as_str().expect("token").to_owned();
    let ok_ct = post(
        &h,
        "/v1/messages/count_tokens",
        &one_tok,
        json!({ "model": h.model_id, "messages": [{ "role": "user", "content": "1" }] }),
        None,
    )
    .await;
    assert_eq!(ok_ct.0, StatusCode::OK, "{}", ok_ct.2);
    let (rl_s, rl_h, rl_v) = post(
        &h,
        "/v1/messages/count_tokens",
        &one_tok,
        json!({ "model": h.model_id, "messages": [{ "role": "user", "content": "2" }] }),
        None,
    )
    .await;
    assert_eq!(rl_s, StatusCode::TOO_MANY_REQUESTS, "{rl_v}");
    assert!(hdr(&rl_h, "retry-after").is_some());
    assert_eq!(hdr(&rl_h, "x-ratelimit-limit-requests"), Some("1"));
    assert_eq!(hdr(&rl_h, "x-ratelimit-remaining-requests"), Some("0"));
    assert_eq!(hdr(&rl_h, "x-kurokeep-request-id").map(str::len), Some(36));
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
