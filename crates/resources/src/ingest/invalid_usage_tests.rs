//! Real-Postgres tests for ingest ledger confirmation and negative embed usage.
//! DB failures in `fail_invalid_usage` leave the request open for recovery.

use std::str::FromStr;

use kernel::Code;
use serde_json::json;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use uuid::Uuid;

use super::settle::fail_invalid_usage;
use crate::{
    config::Pricing,
    model::{EmbedResult, Native},
    process_metrics::ProcessMetrics,
};

fn test_pricing() -> Pricing {
    Pricing {
        input_micros_per_mtok: 1_000,
        output_micros_per_mtok: 0,
        cache_read_micros_per_mtok: None,
        cache_write_micros_per_mtok: None,
        reasoning_micros_per_mtok: None,
    }
}

async fn setup_ingest_fixture() -> (String, PgPool, Uuid) {
    let url = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    kernel::test_db::create_database(&url, false).await;
    let db = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect test db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    let tag = &Uuid::new_v4().simple().to_string()[..10];
    let app_id = format!("app-{tag}");
    let vec_id = format!("vec-{tag}");
    let emb_id = format!("emb-{tag}");
    let principal_id = Uuid::now_v7();
    let request_id = Uuid::now_v7();

    sqlx::query("INSERT INTO apps (id, display_name, enabled) VALUES ($1, 'App', true)")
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
    sqlx::query(
        "INSERT INTO resources (id, kind, display_name, enabled, current_revision)
         VALUES ($1, 'vector', 'Vec', true, 1)",
    )
    .bind(&vec_id)
    .execute(&db)
    .await
    .expect("vec res");
    sqlx::query(
        "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, resource_revision, operation, outcome)
         VALUES ($1, $2, $3, $4, 1, 'model.embed', 'started')",
    )
    .bind(request_id)
    .bind(&app_id)
    .bind(principal_id)
    .bind(&emb_id)
    .execute(&db)
    .await
    .expect("resource request");
    sqlx::query(
        "INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state, est_tokens, est_cost_micros)
         VALUES ($1, $2, $3, $4, 1, 'model.embed', '2026-11-01', 'dispatched', 25, 0)",
    )
    .bind(request_id)
    .bind(&app_id)
    .bind(principal_id)
    .bind(&emb_id)
    .execute(&db)
    .await
    .expect("paid op");
    sqlx::query(
        "INSERT INTO corpus_ingest_jobs (
            request_id, resource_id, resource_revision, store_system_id, store_database, store_schema,
            doc_generation, app_id, corpus, corpus_title, embedding_resource, embedding_model, model_version,
            dimension, document_id, title, source_ref, visibility, chunks_count, state, pending_chunks
         ) VALUES ($1,$2,1,1,'db','vec',1,$3,'c',NULL,$4,'m','1',4,'doc','T','ref','corpus',1,'pending',$5)",
    )
    .bind(request_id)
    .bind(&vec_id)
    .bind(&app_id)
    .bind(&emb_id)
    .bind(json!(["chunk"]))
    .execute(&db)
    .await
    .expect("ingest job");

    (url, db, request_id)
}

async fn set_ledger_state(db: &PgPool, request_id: Uuid, state: &str) {
    sqlx::query("UPDATE paid_operations SET state = $2 WHERE request_id = $1")
        .bind(request_id)
        .bind(state)
        .execute(db)
        .await
        .expect("set ledger state");
}

#[tokio::test]
async fn settle_embed_outcome_fails_closed_when_ledger_already_released_no_charge() {
    let (_url, db, request_id) = setup_ingest_fixture().await;
    set_ledger_state(&db, request_id, "released_no_charge").await;
    let metrics = ProcessMetrics::new();
    let mut expected = metrics.snapshot();

    let err = super::settle_embed_outcome(
        &db,
        &metrics,
        request_id,
        (25, 0),
        Some(test_pricing()),
        1,
        4,
        Ok(EmbedResult {
            vectors: vec![vec![1.0; 4]],
            input_tokens: 12,
            native: Native::default(),
        }),
    )
    .await
    .expect_err("released ledger must block vector persistence");
    assert_eq!(err.code, Code::Unavailable);
    assert_eq!(err.request_id, Some(request_id));

    let op_state: String = sqlx::query_scalar("SELECT state FROM paid_operations WHERE request_id = $1")
        .bind(request_id)
        .fetch_one(&db)
        .await
        .expect("paid op unchanged");
    assert_eq!(op_state, "released_no_charge");

    let job: (String, bool, bool) = sqlx::query_as(
        "SELECT state, pending_vectors IS NULL, usage_json IS NULL
         FROM corpus_ingest_jobs WHERE request_id = $1",
    )
    .bind(request_id)
    .fetch_one(&db)
    .await
    .expect("job unchanged");
    assert_eq!(job, ("pending".into(), true, true));

    let (app, resource, operation, outcome): (String, String, String, String) =
        sqlx::query_as("SELECT app_id, resource_id, operation, outcome FROM resource_requests WHERE id = $1")
            .bind(request_id)
            .fetch_one(&db)
            .await
            .expect("request closed");
    assert_eq!(outcome, "unavailable");
    expected.requests.insert((app, resource, operation, outcome), 1);
    assert_eq!(metrics.snapshot(), expected);
}

#[tokio::test]
async fn settle_embed_outcome_confirms_already_settled_without_double_counting_metrics() {
    let (_url, db, request_id) = setup_ingest_fixture().await;
    set_ledger_state(&db, request_id, "settled").await;
    let metrics = ProcessMetrics::new();
    let before = metrics.snapshot();

    super::settle_embed_outcome(
        &db,
        &metrics,
        request_id,
        (25, 0),
        Some(test_pricing()),
        1,
        4,
        Ok(EmbedResult {
            vectors: vec![vec![1.0; 4]],
            input_tokens: 12,
            native: Native::default(),
        }),
    )
    .await
    .expect("matching terminal state must allow vector persistence");

    let job: (String, bool) = sqlx::query_as(
        "SELECT state, pending_vectors IS NOT NULL FROM corpus_ingest_jobs WHERE request_id = $1",
    )
    .bind(request_id)
    .fetch_one(&db)
    .await
    .expect("embedded job");
    assert_eq!(job, ("embedded".into(), true));
    assert_eq!(metrics.snapshot(), before);
}

#[tokio::test]
async fn no_charge_ingest_paths_fail_closed_when_ledger_already_unresolved() {
    let (_url, dispatch_db, dispatch_id) = setup_ingest_fixture().await;
    let (_url, provider_db, provider_id) = setup_ingest_fixture().await;
    set_ledger_state(&dispatch_db, dispatch_id, "unresolved").await;
    set_ledger_state(&provider_db, provider_id, "unresolved").await;
    let metrics = ProcessMetrics::new();

    let dispatch_err =
        super::release_dispatch_failed(&dispatch_db, &metrics, dispatch_id, Code::Conflict, "conflict")
            .await
            .expect("unconfirmed release returns an API error");
    let provider_err = super::settle_embed_outcome(
        &provider_db,
        &metrics,
        provider_id,
        (25, 0),
        Some(test_pricing()),
        1,
        4,
        Err((true, "provider_error")),
    )
    .await
    .expect_err("unconfirmed release must block the job update");

    for (db, request_id, err) in [
        (&dispatch_db, dispatch_id, dispatch_err),
        (&provider_db, provider_id, provider_err),
    ] {
        assert_eq!(err.code, Code::Unavailable);
        assert_eq!(err.request_id, Some(request_id));

        let row: (String, String, Option<String>, Option<String>, String) = sqlx::query_as(
            "SELECT p.state, j.state, j.error_code, j.error_message, r.outcome
             FROM paid_operations p
             JOIN corpus_ingest_jobs j ON j.request_id = p.request_id
             JOIN resource_requests r ON r.id = p.request_id
             WHERE p.request_id = $1",
        )
        .bind(request_id)
        .fetch_one(db)
        .await
        .expect("ingest state and request outcome");
        assert_eq!(
            row,
            (
                "unresolved".into(),
                "pending".into(),
                None,
                None,
                "unavailable".into()
            )
        );
    }
}

#[tokio::test]
async fn negative_input_tokens_settles_unresolved_through_ingest_outcome() {
    let (_url, db, request_id) = setup_ingest_fixture().await;
    let metrics = ProcessMetrics::new();

    let err = super::settle_embed_outcome(
        &db,
        &metrics,
        request_id,
        (25, 0),
        Some(test_pricing()),
        1,
        4,
        Ok(EmbedResult {
            vectors: vec![vec![1.0; 4]],
            input_tokens: -5,
            native: Native::default(),
        }),
    )
    .await
    .expect_err("negative input_tokens must return ApiError");
    assert_eq!(err.code, Code::UpstreamFailed);

    let op_state: (String, Option<String>, i64) = sqlx::query_as(
        "SELECT state, unresolved_reason, est_tokens FROM paid_operations WHERE request_id = $1",
    )
    .bind(request_id)
    .fetch_one(&db)
    .await
    .expect("paid op after");
    assert_eq!(op_state.0, "unresolved");
    assert_eq!(op_state.1.as_deref(), Some("invalid_usage"));
    assert_eq!(op_state.2, 25);

    let job_state: (String, Option<String>) =
        sqlx::query_as("SELECT state, error_code FROM corpus_ingest_jobs WHERE request_id = $1")
            .bind(request_id)
            .fetch_one(&db)
            .await
            .expect("job after");
    assert_eq!(job_state.0, "failed");
    assert_eq!(job_state.1.as_deref(), Some("upstream_failed"));

    let req_outcome: String = sqlx::query_scalar("SELECT outcome FROM resource_requests WHERE id = $1")
        .bind(request_id)
        .fetch_one(&db)
        .await
        .expect("outcome");
    assert_eq!(req_outcome, "upstream_failed");
}

#[tokio::test]
async fn fail_invalid_usage_propagates_db_error_without_closing_request() {
    let (url, db, request_id) = setup_ingest_fixture().await;

    let mut lock_tx = db.begin().await.expect("begin lock tx");
    sqlx::query("SELECT 1 FROM paid_operations WHERE request_id = $1 FOR UPDATE")
        .bind(request_id)
        .execute(&mut *lock_tx)
        .await
        .expect("lock paid_operations row");

    let opts = PgConnectOptions::from_str(&url)
        .expect("parse pg url")
        .options([("lock_timeout", "50ms")]);
    let short_db = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .expect("connect short lock pool");

    let metrics = ProcessMetrics::new();
    let res = fail_invalid_usage(&short_db, &metrics, request_id, (25, 0), Some(test_pricing())).await;
    drop(lock_tx);
    let err = res.expect_err("locked paid_operations row must fail fail_invalid_usage");
    assert_eq!(err.code, Code::Internal);

    let op_state: String = sqlx::query_scalar("SELECT state FROM paid_operations WHERE request_id = $1")
        .bind(request_id)
        .fetch_one(&db)
        .await
        .expect("paid op unchanged");
    assert_eq!(op_state, "dispatched");

    let job_state: String = sqlx::query_scalar("SELECT state FROM corpus_ingest_jobs WHERE request_id = $1")
        .bind(request_id)
        .fetch_one(&db)
        .await
        .expect("job unchanged");
    assert_eq!(job_state, "pending");

    let req_outcome: String = sqlx::query_scalar("SELECT outcome FROM resource_requests WHERE id = $1")
        .bind(request_id)
        .fetch_one(&db)
        .await
        .expect("outcome unchanged");
    assert_eq!(req_outcome, "started");
}
