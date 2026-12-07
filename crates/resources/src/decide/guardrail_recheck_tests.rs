//! Deterministic real-Postgres test for the `decide` guardrail-lock duplicate recheck branch.
//! Exercises `prepare_or_recheck_texts_cached` with an active `guardrail_locks` row and a
//! committed `idempotency_keys` row (the exact state after a concurrent retry misses the initial
//! `lookup_duplicate` while the winner activates a lock), so this test fails if the lock-error
//! recheck branch is removed.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use axum::{body::to_bytes, http::StatusCode};
use kernel::{
    Code,
    authz::Operation,
    config::{OriginConfig, OriginKind},
    context::RequestCtx,
    sha256_hex,
};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

use crate::{
    accounting::{IdemKey, request_hash},
    guardrails::{cache::PolicyCache, prepared::prepare_or_recheck_texts_cached},
    requests::Ask,
};

#[tokio::test]
async fn lock_error_rechecks_duplicate_key_and_enforces_grant_on_replay() {
    let url = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    kernel::test_db::create_database(&url, false).await;
    let db = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("connect test db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    let app_id = format!("app-{}", Uuid::now_v7().simple());
    let res_id = format!("dec-{}", Uuid::now_v7().simple());
    let policy_id = format!("pol-{}", Uuid::now_v7().simple());
    let principal_id = Uuid::now_v7();
    let orig_req_id = Uuid::now_v7();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;

    sqlx::query("INSERT INTO apps (id, display_name, enabled) VALUES ($1, 'Test App', true)")
        .bind(&app_id)
        .execute(&db)
        .await
        .expect("app");
    sqlx::query(
        "INSERT INTO principals (id, issuer, subject, display_name, is_operator)
         VALUES ($1, 'https://issuer.test', $2, 'User', false)",
    )
    .bind(principal_id)
    .bind(format!("sub-{principal_id}"))
    .execute(&db)
    .await
    .expect("principal");
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(principal_id)
        .bind(&app_id)
        .execute(&db)
        .await
        .expect("user_app_access");
    sqlx::query(
        "INSERT INTO resources (id, kind, display_name, enabled, current_revision)
         VALUES ($1, 'model', 'Decide Res', true, 1)",
    )
    .bind(&res_id)
    .execute(&db)
    .await
    .expect("resource");
    sqlx::query(
        "INSERT INTO resource_revisions (resource_id, revision, config, capabilities, created_by)
         VALUES ($1, 1, $2, ARRAY['model.decide'], $3)",
    )
    .bind(&res_id)
    .bind(json!({
        "provider": "http_fixture",
        "endpoint": "http://127.0.0.1:19999",
        "decide": { "model": "fixture-chat", "output": { "kind": "label", "labels": ["a", "b"] } }
    }))
    .bind(principal_id)
    .execute(&db)
    .await
    .expect("revision");
    sqlx::query(
        "INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1, $2, 'model.decide')",
    )
    .bind(&app_id)
    .bind(&res_id)
    .execute(&db)
    .await
    .expect("app grant");
    sqlx::query(
        "INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.decide')",
    )
    .bind(principal_id)
    .bind(&res_id)
    .execute(&db)
    .await
    .expect("user grant");

    // Seed an active guardrail lock + a settled winner for `winner_key`.
    sqlx::query(
        "INSERT INTO guardrail_policies (id, display_name, app_id, stage, action, priority, enabled, rules, created_by)
         VALUES ($1, 'Lock Pol', $2, 'input', 'redact', 10, true, '[]'::jsonb, $3)",
    )
    .bind(&policy_id)
    .bind(&app_id)
    .bind(principal_id)
    .execute(&db)
    .await
    .expect("policy");
    sqlx::query(
        "INSERT INTO guardrail_locks (id, policy_id, app_id, principal_id, reason, locked_until)
         VALUES ($1, $2, $3, $4, 'Locked after hit threshold', now() + interval '30 minutes')",
    )
    .bind(Uuid::now_v7())
    .bind(&policy_id)
    .bind(&app_id)
    .bind(principal_id)
    .execute(&db)
    .await
    .expect("lock");

    let winner_key = IdemKey {
        raw: format!("v1.{now_secs}.recheckwinner0001"),
        issued: now_secs,
    };
    let expected_hash = request_hash(
        &winner_key,
        Operation::ModelDecide.as_str(),
        "raw-hash-1",
        &res_id,
        1,
    );
    sqlx::query(
        "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, resource_revision, operation, outcome)
         VALUES ($1, $2, $3, $4, 1, 'model.decide', 'ok')",
    )
    .bind(orig_req_id)
    .bind(&app_id)
    .bind(principal_id)
    .bind(&res_id)
    .execute(&db)
    .await
    .expect("orig request");
    sqlx::query(
        "INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state, est_tokens, est_cost_micros)
         VALUES ($1, $2, $3, $4, 1, 'model.decide', '2026-11-01', 'settled', 10, 0)",
    )
    .bind(orig_req_id)
    .bind(&app_id)
    .bind(principal_id)
    .bind(&res_id)
    .execute(&db)
    .await
    .expect("paid op");
    sqlx::query(
        "INSERT INTO idempotency_keys (app_id, principal_id, key_hash, request_hash, request_id, expires_at)
         VALUES ($1, $2, $3, $4, $5, now() + interval '1 hour')",
    )
    .bind(&app_id)
    .bind(principal_id)
    .bind(sha256_hex(&winner_key.raw))
    .bind(&expected_hash)
    .bind(orig_req_id)
    .execute(&db)
    .await
    .expect("idem key");

    let mk_ctx = || RequestCtx {
        id: Uuid::now_v7(),
        origin: Arc::new(OriginConfig {
            host: "app.test".into(),
            kind: OriginKind::App,
            app: Some(app_id.clone()),
            public_url: "http://app.test".into(),
            login: None,
        }),
        preview_label: None,
        client_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        trace: kernel::trace_context::TraceContext::synthetic(),
    };

    let metrics = crate::process_metrics::ProcessMetrics::new();
    let cache = PolicyCache::new();

    // 1. Matching key hits active lock -> recheck resolves to 200 duplicate with winner's request_id.
    let ctx1 = mk_ctx();
    let ask1 = Ask {
        ctx: &ctx1,
        app: &app_id,
        principal: principal_id,
        resource: &res_id,
        op: Operation::ModelDecide,
        api_key_id: None,
        key_monthly_budget_micros: None,
        key_tpm_limit: None,
        route_id: None,
        parent_request_id: None,
    };
    let mut texts1 = vec!["Approve".to_owned()];
    let res1 = prepare_or_recheck_texts_cached(
        &db,
        &metrics,
        &cache,
        &ask1,
        Some((&winner_key, &expected_hash)),
        &mut texts1,
    )
    .await
    .expect("recheck must resolve duplicate instead of returning lock error");
    let dup_resp = res1.err().expect("must return duplicate response");
    assert_eq!(dup_resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(dup_resp.into_body(), 1 << 20).await.expect("bytes")).expect("json");
    assert_eq!(body["duplicate"], true);
    assert_eq!(body["request_id"], orig_req_id.to_string());
    assert_eq!(body["billing_state"], "settled");

    // 2. Non-matching new key under the same active lock still fails with guardrail_lock Forbidden.
    let new_key = IdemKey {
        raw: format!("v1.{now_secs}.brandnewkey000001"),
        issued: now_secs,
    };
    let ctx2 = mk_ctx();
    let ask2 = Ask { ctx: &ctx2, ..ask1 };
    let mut texts2 = vec!["Approve".to_owned()];
    let err2 = prepare_or_recheck_texts_cached(
        &db,
        &metrics,
        &cache,
        &ask2,
        Some((&new_key, "other-hash")),
        &mut texts2,
    )
    .await
    .err()
    .expect("new key must remain locked");
    assert_eq!(err2.code, Code::Forbidden);
    assert_eq!(err2.field.as_deref(), Some("guardrail_lock"));

    // 3. Revoking the grant causes the recheck path's requests::admit to fail closed with Forbidden.
    sqlx::query("DELETE FROM user_resource_grants WHERE principal_id = $1 AND resource_id = $2")
        .bind(principal_id)
        .bind(&res_id)
        .execute(&db)
        .await
        .expect("revoke grant");
    let ctx3 = mk_ctx();
    let ask3 = Ask { ctx: &ctx3, ..ask1 };
    let mut texts3 = vec!["Approve".to_owned()];
    let err3 = prepare_or_recheck_texts_cached(
        &db,
        &metrics,
        &cache,
        &ask3,
        Some((&winner_key, &expected_hash)),
        &mut texts3,
    )
    .await
    .err()
    .expect("revoked grant must not return duplicate receipt");
    assert_eq!(err3.code, Code::Forbidden);
}
