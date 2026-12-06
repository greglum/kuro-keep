//! Full-stack integration tests for model failover routing, governed Streamable HTTP MCP
//! (`POST /mcp`), expanded API key scopes, usage breakdowns, and Prometheus metrics.

#![allow(clippy::unwrap_used)]

mod mcp_support;
#[path = "mcp_and_routing/modern.rs"]
mod modern;
#[path = "mcp_and_routing/protocol.rs"]
mod protocol;

use axum::http::{Method, StatusCode, header};
use serde_json::{Value, json};
use sqlx::types::Uuid;

#[tokio::test]
async fn model_failover_routing_governed_mcp_and_metrics_work_end_to_end() {
    let h = mcp_support::setup().await;
    let (key_full_id, tok_full) = h.create_key("full-agent", &["model.generate", "sql.query"]).await;
    let (_key_gen_id, tok_gen) = h.create_key("gen-only", &["model.generate"]).await;

    // 1. Failover route from unreachable primary to healthy fixture backup.
    let (s, v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/routes",
            Some(json!({
                "id": "chat-prod",
                "display_name": "Production Chat Failover",
                "app_id": h.app_id,
                "strategy": "failover",
                "targets": [
                    { "resource_id": h.bad_model_id, "weight": 100 },
                    { "resource_id": h.good_model_id, "weight": 50 }
                ],
                "enabled": true
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "create route: {v}");

    let (s, _, raw) = h
        .bearer(Method::GET, &h.app_host, "/v1/models", Some(&tok_full), None)
        .await;
    assert_eq!(s, StatusCode::OK);
    let models_json: Value = serde_json::from_slice(&raw).expect("models json");
    let model_ids: Vec<&str> = models_json["data"]
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(
        model_ids.contains(&"chat-prod"),
        "route alias in /v1/models: {models_json}"
    );

    // Sync chat through failover route automatically falls back to good_backup.
    let (s, hdrs, raw) = h
        .bearer(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            Some(json!({
                "model": "chat-prod",
                "messages": [{ "role": "user", "content": "Hello failover" }],
                "stream": false
            })),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "sync failover: {}",
        String::from_utf8_lossy(&raw)
    );
    assert_eq!(
        hdrs.get("x-kurokeep-route").and_then(|v| v.to_str().ok()),
        Some("chat-prod")
    );
    assert_eq!(
        hdrs.get("x-kurokeep-model").and_then(|v| v.to_str().ok()),
        Some(h.good_model_id.as_str())
    );
    let chat_json: Value = serde_json::from_slice(&raw).expect("chat json");
    assert_eq!(chat_json["model"], "chat-prod");
    assert!(
        !chat_json["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("")
            .is_empty()
    );

    let primary_state: String = sqlx::query_scalar(
        "SELECT state FROM paid_operations WHERE resource_id = $1 ORDER BY reserved_at DESC LIMIT 1",
    )
    .bind(&h.bad_model_id)
    .fetch_one(&h.db)
    .await
    .expect("primary paid row");
    assert_eq!(primary_state, "released_no_charge");

    // Deterministic failover + idempotency replay accounting check:
    // 1) Primary fails cleanly (released_no_charge), backup settles once.
    // 2) Replaying the exact same Idempotency-Key returns duplicate pointing to the settled backup
    //    with zero extra upstream calls and zero extra reservations.
    // 3) Reusing the same Idempotency-Key with a different body is rejected with 409 conflict.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("unix time")
        .as_secs();
    let idem_key = format!("v1.{now}.failoverreplay0001");
    let replay_body = json!({
        "model": "chat-prod",
        "messages": [{ "role": "user", "content": "Idempotent failover check" }],
        "stream": false
    });
    let dispatches_before = h.rec.total();
    let (s1, hdrs1, raw1) = h
        .bearer_with_headers(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            &[("idempotency-key", &idem_key)],
            Some(replay_body.clone()),
        )
        .await;
    assert_eq!(
        s1,
        StatusCode::OK,
        "first idempotent failover: {}",
        String::from_utf8_lossy(&raw1)
    );
    assert_eq!(
        hdrs1.get("x-kurokeep-model").and_then(|v| v.to_str().ok()),
        Some(h.good_model_id.as_str())
    );
    assert_eq!(
        h.rec.total(),
        dispatches_before + 1,
        "exactly one backup upstream dispatch"
    );
    let paid_count_after_first: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM paid_operations WHERE app_id = $1")
            .bind(&h.app_id)
            .fetch_one(&h.db)
            .await
            .expect("paid count");
    let settled_req_id: Uuid = sqlx::query_scalar(
        "SELECT request_id FROM paid_operations WHERE resource_id = $1 AND state = 'settled' ORDER BY reserved_at DESC LIMIT 1",
    )
    .bind(&h.good_model_id)
    .fetch_one(&h.db)
    .await
    .expect("settled backup id");

    let (s2, _, raw2) = h
        .bearer_with_headers(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            &[("idempotency-key", &idem_key)],
            Some(replay_body),
        )
        .await;
    assert_eq!(
        s2,
        StatusCode::OK,
        "replay status: {}",
        String::from_utf8_lossy(&raw2)
    );
    let replay_json: Value = serde_json::from_slice(&raw2).expect("replay json");
    assert_eq!(replay_json["duplicate"], true, "replay response: {replay_json}");
    assert_eq!(replay_json["request_id"], settled_req_id.to_string());
    assert_eq!(replay_json["billing_state"], "settled");
    assert_eq!(
        h.rec.total(),
        dispatches_before + 1,
        "replay must not hit upstream again"
    );
    let paid_count_after_replay: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM paid_operations WHERE app_id = $1")
            .bind(&h.app_id)
            .fetch_one(&h.db)
            .await
            .expect("paid count replay");
    assert_eq!(
        paid_count_after_replay, paid_count_after_first,
        "replay creates zero reservations"
    );

    let (s3, _, raw3) = h
        .bearer_with_headers(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            &[("idempotency-key", &idem_key)],
            Some(json!({
                "model": "chat-prod",
                "messages": [{ "role": "user", "content": "Different body same key" }],
                "stream": false
            })),
        )
        .await;
    assert_eq!(
        s3,
        StatusCode::CONFLICT,
        "conflict status: {}",
        String::from_utf8_lossy(&raw3)
    );
    assert_eq!(
        h.rec.total(),
        dispatches_before + 1,
        "conflict must not hit upstream"
    );

    // Exhausted failover route (only failing target) keeps the Idempotency-Key bound afterward.
    let (s_bad, v_bad) = h
        .admin(
            Method::POST,
            "/api/v1/admin/routes",
            Some(json!({
                "id": "chat-broken",
                "display_name": "Broken Route",
                "app_id": h.app_id,
                "strategy": "failover",
                "targets": [{ "resource_id": h.bad_model_id, "weight": 100 }],
                "enabled": true
            })),
        )
        .await;
    assert_eq!(s_bad, StatusCode::CREATED, "create broken route: {v_bad}");
    let broken_key = format!("v1.{now}.brokenkey000000002");
    let (sb1, _, _) = h
        .bearer_with_headers(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            &[("idempotency-key", &broken_key)],
            Some(json!({
                "model": "chat-broken",
                "messages": [{ "role": "user", "content": "All targets fail" }]
            })),
        )
        .await;
    assert_eq!(sb1, StatusCode::BAD_GATEWAY);
    let (sb2, _, _) = h
        .bearer_with_headers(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            &[("idempotency-key", &broken_key)],
            Some(json!({
                "model": "chat-broken",
                "messages": [{ "role": "user", "content": "Reused key with new body" }]
            })),
        )
        .await;
    assert_eq!(
        sb2,
        StatusCode::CONFLICT,
        "exhausted failover must keep key bound"
    );
    let _ = h
        .admin(Method::DELETE, "/api/v1/admin/routes/chat-broken", None)
        .await;

    // SSE stream through failover route also succeeds and sets routing headers.
    let (s, hdrs, raw) = h
        .bearer(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            Some(json!({
                "model": "chat-prod",
                "messages": [{ "role": "user", "content": "Stream failover" }],
                "stream": true,
                "stream_options": { "include_usage": true }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        hdrs.get("x-kurokeep-route").and_then(|v| v.to_str().ok()),
        Some("chat-prod")
    );
    assert_eq!(
        hdrs.get("x-kurokeep-model").and_then(|v| v.to_str().ok()),
        Some(h.good_model_id.as_str())
    );
    assert!(String::from_utf8_lossy(&raw).contains("data: [DONE]"));

    protocol::assert_mcp_protocol(&h, &key_full_id, tok_full, tok_gen).await;

    // 3. Usage breakdown + Prometheus metrics endpoints.
    let (s, bd) = h
        .admin(
            Method::GET,
            &format!("/api/v1/admin/usage/breakdown?days=30&app_id={}", h.app_id),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "breakdown: {bd}");
    assert_eq!(bd["window_days"], 30);
    assert!(!bd["by_model"].as_array().expect("by_model").is_empty());
    assert!(
        bd["by_key"]
            .as_array()
            .expect("by_key")
            .iter()
            .any(|k| k["key_id"] == key_full_id && k["requests"].as_i64().unwrap_or(0) >= 3)
    );

    // Give the four simple gauges distinct values (2 keys, 1 route, 3 prompts, 4 threads) so a
    // mixed-up column in their shared query fails. The disabled prompt must not count.
    sqlx::query(
        "INSERT INTO prompts (id, display_name, current_version, enabled)
         VALUES ('metrics-a', 'A', 1, true), ('metrics-b', 'B', 1, true), ('metrics-off', 'Off', 1, false)",
    )
    .execute(&h.db)
    .await
    .expect("seed prompts");
    for i in 0..4 {
        sqlx::query("INSERT INTO threads (id, app_id, principal_id, title) VALUES ($1, $2, $3, $4)")
            .bind(Uuid::new_v4())
            .bind(&h.app_id)
            .bind(h.user_id)
            .bind(format!("metrics {i}"))
            .execute(&h.db)
            .await
            .expect("seed thread");
    }

    let (s, hdrs, raw) = h.admin_raw(Method::GET, "/api/v1/admin/metrics", None).await;
    assert_eq!(s, StatusCode::OK);
    let ct = hdrs
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.starts_with("text/plain; version=0.0.4"), "content-type: {ct}");
    let metrics = String::from_utf8_lossy(&raw);
    for needle in [
        "# TYPE kurokeep_requests_total counter",
        "# TYPE kurokeep_tokens_total counter",
        "# TYPE kurokeep_cost_micros_total counter",
        "# TYPE kurokeep_guardrail_events_total counter",
        "# TYPE kurokeep_retained_requests gauge",
        "# TYPE kurokeep_retained_tokens gauge",
        "# TYPE kurokeep_retained_cost_micros gauge",
        "# TYPE kurokeep_retained_guardrail_events gauge",
        "kurokeep_requests_total{",
        "kurokeep_tokens_total{",
        "kurokeep_cost_micros_total{",
        "kurokeep_retained_requests{",
        "kurokeep_retained_tokens{",
        "kurokeep_retained_cost_micros{",
    ] {
        assert!(metrics.contains(needle), "missing {needle} in:\n{metrics}");
    }
    for (name, value) in [
        ("kurokeep_active_api_keys", 2),
        ("kurokeep_enabled_routes", 1),
        ("kurokeep_enabled_prompts", 3),
        ("kurokeep_stored_threads", 4),
    ] {
        assert!(
            metrics.lines().any(|l| l == format!("{name} {value}")),
            "want {name} {value} in:\n{metrics}"
        );
    }

    // Route update + delete lifecycle.
    let (s, _) = h
        .admin(
            Method::PATCH,
            "/api/v1/admin/routes/chat-prod",
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    // The delete is audited once; repeating it is refused and adds no success event.
    for expected in [StatusCode::OK, StatusCode::NOT_FOUND] {
        let (s, v) = h
            .admin(Method::DELETE, "/api/v1/admin/routes/chat-prod", None)
            .await;
        assert_eq!(s, expected, "delete route: {v}");
        if expected == StatusCode::OK {
            assert_eq!(v, json!({ "deleted": true, "id": "chat-prod" }));
        } else {
            assert_eq!(v["error"]["code"], "not_found");
        }
        let events: Value = sqlx::query_scalar(
            "SELECT COALESCE(jsonb_agg(jsonb_build_array(a.target_kind, a.detail, a.request_id IS NOT NULL)), '[]')
               FROM audit_events a
               JOIN sessions s ON s.principal_id = a.actor_principal AND s.kind = 'management'
              WHERE s.host = $1 AND a.action = 'route.delete' AND a.target_id = 'chat-prod'
                AND a.outcome = 'success'",
        )
        .bind(&h.mgmt_host)
        .fetch_one(&h.db)
        .await
        .expect("audit events");
        assert_eq!(events, json!([["model_route", {}, true]]));
    }

    // Clean up test reader role from the shared PostgreSQL cluster.
    let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "REASSIGN OWNED BY {} TO CURRENT_USER; DROP OWNED BY {}; DROP ROLE IF EXISTS {}",
        h.reader_role, h.reader_role, h.reader_role
    )))
    .execute(&h.db)
    .await;
}

#[tokio::test]
async fn route_and_resource_creation_share_one_id_namespace() {
    let h = mcp_support::setup().await;
    let routes = "/api/v1/admin/routes";
    let resources = "/api/v1/admin/resources";
    let route = |id: &str| {
        Some(json!({
            "id": id,
            "display_name": id,
            "app_id": h.app_id,
            "strategy": "failover",
            "targets": [{ "resource_id": h.good_model_id }],
            "enabled": false
        }))
    };
    let model = |id: &str| {
        Some(json!({
            "id": id,
            "kind": "model",
            "display_name": id,
            "config": {
                "provider": "http_fixture",
                "endpoint": "http://127.0.0.1:9",
                "generate": { "model": "fixture-gen" }
            }
        }))
    };
    let assert_conflict = |(status, body): (StatusCode, Value)| {
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "conflict");
        assert_eq!(body["error"]["field"], "/id");
    };

    assert_conflict(h.admin(Method::POST, routes, route(&h.sql_res_id)).await);

    let existing_route = format!("alias-{}", h.good_model_id);
    let (status, body) = h.admin(Method::POST, routes, route(&existing_route)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_conflict(h.admin(Method::POST, resources, model(&existing_route)).await);

    let shared = format!("race-{}", h.good_model_id);
    let (new_route, new_resource) = tokio::join!(
        h.admin(Method::POST, routes, route(&shared)),
        h.admin(Method::POST, resources, model(&shared)),
    );
    if new_route.0 == StatusCode::CREATED {
        assert_conflict(new_resource);
    } else {
        assert_eq!(new_resource.0, StatusCode::CREATED, "{}", new_resource.1);
        assert_conflict(new_route);
    }
}
