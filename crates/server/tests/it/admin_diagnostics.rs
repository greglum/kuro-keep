use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    http::{HeaderMap, Method, StatusCode},
    routing::head,
};
use serde_json::{Value, json};
use sqlx::types::Uuid;

use crate::mcp_support::{self, Harness};

const REQUESTS: &str = "/api/v1/admin/requests";
const METRICS: &str = "/api/v1/admin/metrics";

async fn request_detail(h: &Harness, id: &str) -> (StatusCode, Value) {
    h.admin(Method::GET, &format!("{REQUESTS}/{id}"), None).await
}

#[tokio::test]
async fn request_detail_resolves_single_and_failover_attempts_without_payloads() {
    let h = mcp_support::setup().await;
    let (_, token) = h.create_key("diagnostic-key", &["model.generate"]).await;
    let (status, body) = h
        .admin(
            Method::POST,
            "/api/v1/admin/guardrails",
            Some(json!({
                "id": "diagnostic-audit", "display_name": "Diagnostic audit", "app_id": h.app_id,
                "stage": "input", "action": "audit",
                "rules": [{ "kind": "regex", "name": "marker", "pattern": "synthetic-private-prompt" }]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    sqlx::query(
        "WITH resource AS (
             INSERT INTO resources (id, display_name, kind)
             VALUES ('diagnostic-middle', 'Second unavailable target', 'model') RETURNING id
         ), revision AS (
             INSERT INTO resource_revisions (resource_id, revision, config, capabilities)
             SELECT resource.id, v.revision, v.config, v.capabilities
               FROM resource, resource_revisions v WHERE v.resource_id = $1 AND v.revision = 1
             RETURNING resource_id
         ), app_grant AS (
             INSERT INTO app_resource_grants (app_id, resource_id, operation)
             SELECT $2, resource_id, 'model.generate' FROM revision
         )
         INSERT INTO user_resource_grants (principal_id, resource_id, operation)
         SELECT $3, resource_id, 'model.generate' FROM revision",
    )
    .bind(&h.bad_model_id)
    .bind(&h.app_id)
    .bind(h.user_id)
    .execute(&h.db)
    .await
    .expect("grant a second unavailable target");
    let (status, body) = h
        .admin(
            Method::POST,
            "/api/v1/admin/routes",
            Some(json!({
                "id": "diagnostic-route", "display_name": "Diagnostic route", "app_id": h.app_id,
                "strategy": "failover",
                "targets": [
                    { "resource_id": h.bad_model_id },
                    { "resource_id": "diagnostic-middle" },
                    { "resource_id": h.good_model_id }
                ]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    for model in [&*h.good_model_id, "diagnostic-route"] {
        let (status, headers, reply) = h
            .bearer(
                Method::POST,
                &h.app_host,
                "/v1/chat/completions",
                Some(&token),
                Some(json!({
                    "model": model,
                    "messages": [{ "role": "user", "content": "synthetic-private-prompt" }]
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&reply));
        let root = headers["x-mw-request-id"].to_str().expect("root request ID");
        let (status, detail) = request_detail(&h, root).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["root_request_id"], root);
        let attempts = detail["attempts"].as_array().expect("attempts");
        assert_eq!(attempts[0]["id"], root);
        assert!(attempts[0]["parent_request_id"].is_null());
        let last = attempts.last().expect("settled attempt");
        assert_eq!(last["resource_id"], h.good_model_id);
        assert_eq!(last["ledger"]["state"], "settled");
        assert!(last["ledger"]["input_tokens"].as_i64().is_some_and(|n| n > 0));
        assert_ne!(last["key_prefix"], Value::Null);
        assert!(
            attempts
                .iter()
                .any(|a| a["guardrail_hits"][0]["policy_id"] == "diagnostic-audit")
        );
        let serialized = detail.to_string();
        assert!(!serialized.contains("synthetic-private-prompt"));
        assert!(!serialized.contains(&token));
        assert!(!serialized.contains("reconcile_reason"));

        if model == "diagnostic-route" {
            assert_eq!(detail["route_id"], model);
            assert_eq!(detail["attempt_history_available"], true);
            assert_eq!(attempts.len(), 3);
            assert_eq!(attempts[1]["resource_id"], "diagnostic-middle");
            assert_eq!(attempts[0]["resource_id"], h.bad_model_id);
            assert_eq!(attempts[0]["ledger"]["state"], "released_no_charge");
            for attempt in &attempts[1..] {
                assert_eq!(attempt["route_id"], model);
                assert_eq!(attempt["parent_request_id"], root);
                let child = attempt["id"].as_str().expect("child ID");
                let (status, by_child) = request_detail(&h, child).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(by_child, detail);
            }
        } else {
            assert_eq!(attempts.len(), 1);
            assert!(detail["route_id"].is_null());
        }
    }
    assert_eq!(request_detail(&h, "invalid").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        request_detail(&h, &Uuid::nil().to_string()).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn overview_counts_retained_traffic_holds_and_active_governance() {
    let h = mcp_support::setup().await;
    let (active_id, _) = h.create_key("active", &["model.generate"]).await;
    let (expired_id, _) = h.create_key("expired", &["model.generate"]).await;
    sqlx::query("UPDATE api_keys SET expires_at = now() - interval '1 day' WHERE id = $1")
        .bind(Uuid::parse_str(&expired_id).expect("expired key ID"))
        .execute(&h.db)
        .await
        .expect("expire key");
    let request = |outcome: &str, offset: i64| {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, operation, outcome, started_at)
             VALUES (gen_random_uuid(), $1, $2, $3, 'model.generate', $4, now() - ($5 * interval '1 day'))
             RETURNING id",
        )
        .bind(&h.app_id).bind(h.user_id).bind(&h.good_model_id).bind(outcome.to_owned()).bind(offset)
        .fetch_one(&h.db)
    };
    let settled = request("ok", 4).await.expect("settled request");
    let unresolved = request("upstream_failed", 0).await.expect("unresolved request");
    request("upstream_failed", 31).await.expect("old request");
    request("duplicate", 1).await.expect("duplicate request");
    sqlx::query(
        "INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation,
                                      period, state, est_tokens, est_cost_micros, input_tokens, output_tokens, cost_micros)
         SELECT r.id, r.app_id, r.principal_id, r.resource_id, 1, r.operation,
                date_trunc('month', now() AT TIME ZONE 'UTC')::date, x.state,
                x.est_tokens, x.est_cost, x.input, x.output, x.cost
           FROM (VALUES ($1::uuid, 'settled', 10, 5, 3, 2, 7),
                        ($2, 'unresolved', 90, 12, NULL, NULL, NULL)) x(id, state, est_tokens, est_cost, input, output, cost)
           JOIN resource_requests r ON r.id = x.id",
    )
    .bind(settled).bind(unresolved).execute(&h.db).await.expect("seed ledger");
    sqlx::query("UPDATE app_budgets SET token_limit = 100, cost_limit_micros = 20 WHERE app_id = $1")
        .bind(&h.app_id)
        .execute(&h.db)
        .await
        .expect("warn at 90% of tokens");
    sqlx::raw_sql(
        "INSERT INTO apps (id, display_name, enabled) VALUES ('diagnostic-disabled', 'Disabled', false);
         INSERT INTO guardrail_policies (id, display_name, stage, action, rules, enabled)
            VALUES ('probe-on', 'Active', 'input', 'block', '[]', true),
                   ('probe-off', 'Inactive', 'input', 'audit', '[]', false);
         INSERT INTO prompts (id, display_name, current_version, enabled)
            VALUES ('visible', 'Visible', 1, true), ('hidden', 'Hidden', 1, false);
         INSERT INTO model_routes (id, display_name, strategy, targets, enabled)
            VALUES ('route-off', 'Disabled route', 'failover', '[]', false);",
    )
    .execute(&h.db)
    .await
    .expect("seed overview counts");
    sqlx::query(
        "INSERT INTO guardrail_locks (id, policy_id, app_id, principal_id, reason, locked_until, cleared_at)
         SELECT gen_random_uuid(), 'probe-on', $1, $2, 'fixture', until, cleared
           FROM (VALUES (now() + interval '1 hour', NULL), (now() - interval '1 hour', NULL),
                        (now() + interval '1 hour', now())) x(until, cleared)",
    )
    .bind(&h.app_id)
    .bind(h.user_id)
    .execute(&h.db)
    .await
    .expect("seed lock states");
    sqlx::query(
        "INSERT INTO guardrail_hits (id, policy_id, request_id, app_id, principal_id, api_key_id,
                                     stage, rule_kind, action, match_count, created_at)
         SELECT gen_random_uuid(), 'probe-on', $1, $2, $3, $4, 'input', 'regex', 'block', 3, t
           FROM (VALUES (now()), (now() - interval '31 days')) x(t)",
    )
    .bind(unresolved)
    .bind(&h.app_id)
    .bind(h.user_id)
    .bind(Uuid::parse_str(&active_id).expect("key ID"))
    .execute(&h.db)
    .await
    .expect("seed retained and old hits");

    let (status, data) = h.admin(Method::GET, "/api/v1/admin/overview", None).await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(
        data["unresolved"],
        json!({ "count": 1, "held_cost_micros": 12, "held_tokens": 90 })
    );
    assert_eq!(
        data["guardrails"],
        json!({ "enabled_policies": 1, "total_policies": 2, "active_locks": 1 })
    );
    assert_eq!(
        data["gateway"],
        json!({
            "active_keys": 1, "total_keys": 2, "enabled_routes": 0, "total_routes": 1,
            "enabled_prompts": 1, "total_prompts": 2
        })
    );
    assert_eq!(data["apps"]["total"], 2);
    assert_eq!(data["apps"]["enabled"], 1);
    assert_eq!(data["apps"]["with_active_release"], 0);
    assert_eq!(data["apps"]["budget_warning_count"], 1);
    assert_eq!(data["apps"]["budget_warnings"][0]["app_id"], h.app_id);
    assert_eq!(data["apps"]["budget_warnings"][0]["token_ratio"], 0.9);
    assert_eq!(
        data["traffic_30d"],
        json!({
            "requests": 3, "errors": 1, "settled_tokens": 5, "cost_micros": 7, "guardrail_hits": 1
        })
    );

    sqlx::raw_sql(
        "INSERT INTO apps (id, display_name)
         SELECT 'warning-' || n, 'Allowance fixture' FROM generate_series(100, 150) n;
         INSERT INTO app_budgets (app_id, token_limit, max_concurrent)
         SELECT id, 100, 1 FROM apps WHERE id LIKE 'warning-%';
         INSERT INTO paid_app_period_totals (app_id, period, settled_tokens, settled_cost_micros)
         SELECT id, date_trunc('month', now() AT TIME ZONE 'UTC')::date, 100, 1
           FROM apps WHERE id LIKE 'warning-%'",
    )
    .execute(&h.db)
    .await
    .expect("seed more warnings than can be displayed");
    let (status, data) = h.admin(Method::GET, "/api/v1/admin/overview", None).await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["apps"]["budget_warning_count"], 52);
    let warnings = data["apps"]["budget_warnings"].as_array().expect("warnings");
    assert_eq!(warnings.len(), 50);
    assert_eq!(warnings[0]["app_id"], "warning-100");
    assert_eq!(warnings[49]["app_id"], "warning-149");
}

#[tokio::test]
async fn connection_test_checks_reachability_secret_and_audit_under_egress_policy() {
    let h = mcp_support::setup().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("probe fixture");
    let addr = listener.local_addr().expect("probe address");
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let app = Router::new().route(
        "/v1",
        head(move |headers: HeaderMap| {
            let observed = Arc::clone(&observed);
            async move {
                assert!(!headers.contains_key("authorization"));
                observed.fetch_add(1, Ordering::Relaxed);
                (StatusCode::UNAUTHORIZED, "private-provider-body")
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let path = "/api/v1/admin/connections/probe-fixture/test";
    let (status, data) = h
        .admin(
            Method::POST,
            "/api/v1/admin/connections",
            Some(json!({
                "id": "probe-fixture", "display_name": "Probe fixture", "protocol": "openai_compatible",
                "base_url": format!("http://{addr}/v1"), "allow_private_network": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{data}");
    let (status, data) = h.admin(Method::POST, path, None).await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["ok"], true);
    assert_eq!(data["secret_resolved"], true);
    assert_eq!(data["id"], "probe-fixture");
    assert!(data["latency_ms"].as_u64().is_some_and(|ms| ms <= 5_000));
    assert!(data["detail"].as_str().expect("probe detail").contains("401"));
    assert!(!data.to_string().contains("private-provider-body"));

    let (status, data) = h
        .admin(
            Method::PATCH,
            "/api/v1/admin/connections/probe-fixture",
            Some(json!({
                "auth": { "kind": "bearer", "secret": "env:KUROKEEP_CONN_TEST_WAVE36_UNSET" }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    let (status, data) = h.admin(Method::POST, path, None).await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["ok"], false);
    assert_eq!(data["secret_resolved"], false);
    assert!(!data.to_string().contains("KUROKEEP_CONN_TEST_WAVE36_UNSET"));

    // A connection imported outside the admin API still has its egress policy checked at use.
    sqlx::query("UPDATE connections SET allow_private_network = false WHERE id = 'probe-fixture'")
        .execute(&h.db)
        .await
        .expect("remove private access");
    let (status, data) = h.admin(Method::POST, path, None).await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["ok"], false);
    assert_eq!(calls.load(Ordering::Relaxed), 2, "blocked probe sent no request");
    assert_eq!(
        h.admin(Method::POST, "/api/v1/admin/connections/missing/test", None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    let details: Vec<Value> = sqlx::query_scalar(
        "SELECT detail FROM audit_events
          WHERE action = 'connection.test' AND target_kind = 'connection' AND target_id = 'probe-fixture'",
    )
    .fetch_all(&h.db)
    .await
    .expect("probe audit");
    assert_eq!(details.len(), 3);
    assert!(details.iter().any(|detail| detail["ok"] == true));
    assert!(
        details
            .iter()
            .all(|detail| detail.as_object().is_some_and(|d| d.len() == 3))
    );
    server.abort();
}

#[tokio::test]
async fn metrics_keeps_database_snapshot_for_five_seconds() {
    let h = mcp_support::setup().await;
    let gauge = async || {
        let (status, _, bytes) = h.admin_raw(Method::GET, METRICS, None).await;
        assert_eq!(status, StatusCode::OK);
        let body = String::from_utf8(bytes).expect("metrics text");
        body.lines()
            .find(|line| line.starts_with("kurokeep_active_api_keys "))
            .expect("active keys gauge")
            .to_owned()
    };
    assert_eq!(gauge().await, "kurokeep_active_api_keys 0");
    h.create_key("metrics-cache-key", &["model.generate"]).await;
    assert_eq!(gauge().await, "kurokeep_active_api_keys 0");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(gauge().await, "kurokeep_active_api_keys 1");
}

#[tokio::test]
async fn connection_test_saturation_returns_overloaded_and_refused_audit() {
    let h = Arc::new(mcp_support::setup().await);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("addr");
    let in_flight = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    let seen = Arc::clone(&in_flight);
    let wait = Arc::clone(&gate);
    let app = Router::new().route(
        "/v1",
        head(move || {
            let seen = Arc::clone(&seen);
            let wait = Arc::clone(&wait);
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                wait.notified().await;
                StatusCode::OK
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let (st, created) = h
        .admin(
            Method::POST,
            "/api/v1/admin/connections",
            Some(json!({
                "id": "probe-sat", "display_name": "Probe saturation", "protocol": "openai_compatible",
                "base_url": format!("http://{addr}/v1"), "allow_private_network": true
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");

    let probe_path = "/api/v1/admin/connections/probe-sat/test";
    let mut active = Vec::new();
    for _ in 0..8 {
        let h_clone = Arc::clone(&h);
        active.push(tokio::spawn(async move {
            h_clone.admin(Method::POST, probe_path, None).await.0
        }));
    }
    for _ in 0..200 {
        if in_flight.load(Ordering::SeqCst) >= 8 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(in_flight.load(Ordering::SeqCst), 8);

    let (sat_status, sat_body) = h.admin(Method::POST, probe_path, None).await;
    assert_eq!(sat_status, StatusCode::SERVICE_UNAVAILABLE, "{sat_body}");
    assert_eq!(sat_body["error"]["code"], "overloaded");

    let refused_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events
          WHERE action = 'connection.test' AND target_id = 'probe-sat' AND outcome = 'refused'",
    )
    .fetch_one(&h.db)
    .await
    .expect("count refused audit");
    assert_eq!(refused_count, 1);

    gate.notify_waiters();
    for j in active {
        assert_eq!(j.await.expect("probe join"), StatusCode::OK);
    }
    server.abort();
}
