//! SQL, vector and model resources, paid-operation admission and accounting, SSE, the
//! operator resource and ledger API, and the app resource API. See docs/ARCHITECTURE.md.
//!
//! Server wiring: `init` before serving (it runs startup recovery), `prune` on a schedule,
//! and `shutdown` after the HTTP server stops accepting.

mod accounting;
mod admin_connections;
mod admin_corpus;
mod admin_export;
mod admin_ledger;
mod admin_principal_budgets;
mod admin_resources;
mod admin_sql;
mod anthropic_gateway;
mod app_api;
mod body;
mod capabilities;
mod config;
mod connection;
mod decide;
mod egress;
mod embed;
mod gateway_dispatch;
mod generate;
mod guardrails;
mod ingest;
mod ledger;
mod loader;
mod mcp;
mod metrics;
mod model;
mod openai_gateway;
pub mod openapi;
mod paid;
mod process_metrics;
mod prompts;
mod requests;
mod responses_gateway;
mod routing;
mod search;
mod sql;
mod sse;
mod state;
pub mod telemetry;
mod threads;

use std::time::{Duration, Instant};

use axum::{
    Router,
    routing::{delete, get, patch, post, put},
};
use kernel::Kernel;

pub use loader::load_corpus;

/// Lets the server drain tracked resource owners and mark remaining open operations unresolved
/// on shutdown without process-global mutable state.
#[derive(Clone)]
pub struct Handle {
    state: state::State,
}

impl Handle {
    /// Call after the HTTP server stops accepting. Refuses new paid admission, gives owner
    /// tasks `grace` to finish, cancels the rest (they record `unresolved`), then marks any
    /// operation still open as `unresolved` (`shutdown`).
    pub async fn shutdown(&self, grace: Duration) {
        self.state.tracker.close();
        let started = Instant::now();
        if tokio::time::timeout(grace, self.state.tracker.wait())
            .await
            .is_err()
        {
            self.state.shutdown.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(5), self.state.tracker.wait()).await;
        }
        tracing::info!(
            waited_ms = started.elapsed().as_millis() as u64,
            "resource owners drained"
        );
        match ledger::mark_open_unresolved(&self.state.kernel.db, "shutdown").await {
            Ok(0) => {}
            Ok(n) => tracing::warn!(count = n, "open paid operations marked unresolved at shutdown"),
            Err(e) => {
                tracing::error!(kind = %state::db_kind(&e), "could not mark open operations at shutdown")
            }
        }
        self.state
            .telemetry
            .shutdown(grace.min(Duration::from_secs(5)))
            .await;
    }
}

/// Startup recovery, then the router and shutdown handle. Every paid operation still `reserved` or
/// `dispatched` belongs to a process that no longer exists, so it becomes `unresolved`
/// (`process_restart`) before anything is served. Nothing is redispatched. A request row still
/// `started` is closed as `process_restart` too: a hard stop (or a runtime torn down before an
/// `OpenRow` close ran) leaves it behind.
pub async fn init(kernel: Kernel) -> Result<(Router<Kernel>, Handle), String> {
    let recovered = ledger::mark_open_unresolved(&kernel.db, "process_restart")
        .await
        .map_err(|e| format!("paid-operation recovery failed: {}", state::db_kind(&e)))?;
    if recovered > 0 {
        tracing::warn!(
            count = recovered,
            "open paid operations marked unresolved after restart"
        );
    }
    // Like the paid-operation step above, this assumes one middleware per control database
    // (Compose runs one service; Kubernetes runs one replica with the Recreate strategy).
    if let Err(e) = sqlx::query(
        "UPDATE resource_requests SET outcome = 'process_restart', finished_at = now(),
                duration_ms = (extract(epoch FROM now() - started_at) * 1000)::bigint
          WHERE outcome = 'started'",
    )
    .execute(&kernel.db)
    .await
    {
        tracing::warn!(kind = %state::db_kind(&e), "could not close request rows left open by a restart");
    }
    if let Err(e) = sqlx::query(
        "UPDATE threads SET active_turn_id = NULL, active_turn_expires_at = NULL
          WHERE active_turn_id IS NOT NULL",
    )
    .execute(&kernel.db)
    .await
    {
        tracing::warn!(kind = %state::db_kind(&e), "could not release thread turn leases left open by a restart");
    }
    let telemetry =
        telemetry::Telemetry::init(&kernel.config.telemetry, kernel.config.dev_insecure_cookies).await?;
    let state = state::Shared::with_telemetry(kernel, telemetry);
    let handle = Handle { state: state.clone() };
    Ok((router(state), handle))
}

fn router(state: state::State) -> Router<Kernel> {
    let admin = "/api/v1/admin";
    let app = "/_mw/api/v1";
    Router::new()
        .route(
            &format!("{admin}/connections"),
            get(admin_connections::list).post(admin_connections::create),
        )
        .route(
            &format!("{admin}/connections/{{id}}"),
            patch(admin_connections::patch),
        )
        .route(
            &format!("{admin}/resources"),
            get(admin_resources::list).post(admin_resources::create),
        )
        .route(
            &format!("{admin}/resources/{{id}}"),
            patch(admin_resources::patch),
        )
        .route(
            &format!("{admin}/resources/{{id}}/revisions"),
            post(admin_resources::revise),
        )
        .route(
            &format!("{admin}/resources/{{id}}/capabilities"),
            get(capabilities::admin),
        )
        .route(
            &format!("{admin}/resources/{{id}}/corpora"),
            get(admin_resources::corpora),
        )
        .route(
            &format!("{admin}/resources/{{id}}/documents"),
            get(ingest::list_documents).post(ingest::upsert_document),
        )
        .route(
            &format!("{admin}/resources/{{id}}/documents/{{corpus}}/{{document_id}}"),
            delete(ingest::delete_document),
        )
        .route(
            &format!("{admin}/resources/{{id}}/schema"),
            get(admin_sql::browse),
        )
        .route(
            &format!("{admin}/resources/{{id}}/dry-run"),
            post(admin_sql::dry_run),
        )
        .route(
            &format!("{admin}/corpus-grants"),
            get(admin_corpus::list)
                .post(admin_corpus::grant)
                .delete(admin_corpus::revoke),
        )
        .route(&format!("{admin}/requests"), get(admin_ledger::requests))
        .route(
            &format!("{admin}/requests/export"),
            post(admin_export::export_requests),
        )
        .route(&format!("{admin}/usage"), get(admin_ledger::usage))
        .route(
            &format!("{admin}/budgets/{{app}}"),
            get(admin_ledger::get_budget).put(admin_ledger::put_budget),
        )
        .route(
            &format!("{admin}/budgets/{{app}}/principals"),
            get(admin_principal_budgets::list),
        )
        .route(
            &format!("{admin}/budgets/{{app}}/principals/{{principal_id}}"),
            put(admin_principal_budgets::put).delete(admin_principal_budgets::remove),
        )
        .route(&format!("{admin}/operations"), get(admin_ledger::operations))
        .route(
            &format!("{admin}/operations/{{id}}/reconcile"),
            post(admin_ledger::reconcile),
        )
        .route(
            &format!("{admin}/guardrails"),
            get(guardrails::admin::list).post(guardrails::admin::create),
        )
        .route(
            &format!("{admin}/guardrails/evaluate"),
            post(guardrails::admin::evaluate),
        )
        .route(&format!("{admin}/guardrails/hits"), get(guardrails::admin::hits))
        .route(
            &format!("{admin}/guardrails/locks"),
            get(guardrails::admin::locks),
        )
        .route(
            &format!("{admin}/guardrails/locks/{{id}}"),
            delete(guardrails::admin::clear_lock),
        )
        .route(
            &format!("{admin}/guardrails/{{id}}"),
            patch(guardrails::admin::update).delete(guardrails::admin::remove),
        )
        .route(
            &format!("{admin}/prompts"),
            get(prompts::admin::list).post(prompts::admin::create),
        )
        .route(
            &format!("{admin}/prompts/{{id}}"),
            get(prompts::admin::get)
                .put(prompts::admin::revise)
                .patch(prompts::admin::update)
                .delete(prompts::admin::remove),
        )
        .route(
            &format!("{admin}/prompts/{{id}}/render"),
            post(prompts::admin::render),
        )
        .route(
            &format!("{admin}/routes"),
            get(routing::admin::list).post(routing::admin::create),
        )
        .route(
            &format!("{admin}/routes/{{id}}"),
            patch(routing::admin::update).delete(routing::admin::remove),
        )
        .route(&format!("{admin}/usage/breakdown"), get(metrics::breakdown))
        .route(&format!("{admin}/metrics"), get(metrics::prometheus))
        .route(&format!("{app}/app"), get(app_api::app_info))
        .route(&format!("{app}/prompts"), get(prompts::runtime::list_app))
        .route(
            &format!("{app}/prompts/{{id}}/render"),
            post(prompts::runtime::render_app),
        )
        .route(
            &format!("{app}/sql/{{resource}}/{{operation}}"),
            post(app_api::sql),
        )
        .route(
            &format!("{app}/vector/{{resource}}/search"),
            post(search::handler),
        )
        .route(&format!("{app}/search/{{resource}}/query"), post(search::query))
        .route(
            &format!("{app}/models/{{resource}}/generate"),
            post(generate::handler),
        )
        .route(&format!("{app}/models/{{resource}}/embed"), post(embed::handler))
        .route(
            &format!("{app}/models/{{resource}}/decide"),
            post(decide::handler),
        )
        .route(
            &format!("{app}/threads"),
            get(threads::list)
                .post(threads::create)
                .delete(threads::remove_all),
        )
        .route(
            &format!("{app}/threads/{{id}}"),
            get(threads::get).patch(threads::update).delete(threads::remove),
        )
        .route(&format!("{app}/threads/{{id}}/turns"), post(threads::turn))
        .route(&format!("{app}/requests/{{id}}"), get(app_api::request_status))
        .route(&format!("{app}/usage"), get(app_api::usage))
        .route("/v1/models", get(openai_gateway::models))
        .route("/v1/models/{model}", get(openai_gateway::get_model))
        .route("/v1/chat/completions", post(openai_gateway::chat_completions))
        .route("/v1/embeddings", post(openai_gateway::embeddings))
        .route("/v1/messages", post(anthropic_gateway::messages))
        .route("/v1/responses", post(responses_gateway::create))
        .route(
            "/v1/responses/{id}",
            get(responses_gateway::get).delete(responses_gateway::remove),
        )
        .route("/mcp", post(mcp::handle))
        .route_layer(axum::middleware::from_fn_with_state(
            state.telemetry.clone(),
            telemetry::http_span::server_span_layer,
        ))
        .with_state(state)
}

/// Bounded retention for this crate's tables, after releasing ownerless `reserved` holds with no
/// charge (`ledger::mark_stale_reserved`). Never deletes unresolved or open operations,
/// operations from the current budget period, or idempotency records inside their window.
/// Audit events are pruned by `access::prune`.
pub async fn prune(kernel: &Kernel) {
    let l = &kernel.config.limits;
    let batch = i64::from(l.retention_batch);
    // Every owner's deadline starts inside its request and ends within the model timeout.
    let ownerless = l
        .request_timeout_secs
        .saturating_add(l.model_timeout_secs)
        .saturating_add(60);
    match ledger::mark_stale_reserved(&kernel.db, ownerless as f64, batch).await {
        Ok(ids) if ids.is_empty() => {}
        // Request ids only, at most `retention_batch` of them, so an operator can trace each one.
        Ok(ids) => tracing::warn!(
            count = ids.len(),
            request_ids = ?ids,
            "reserved paid operations with no owner released with no charge"
        ),
        Err(e) => tracing::warn!(kind = %state::db_kind(&e), "could not mark ownerless reservations"),
    }
    let days = i32::try_from(l.retention_days).unwrap_or(i32::MAX);
    let period = accounting::period_of(time::OffsetDateTime::now_utc());
    // Idempotency rows outlive their window by the future skew plus 5 s, so an app clock
    // behind the database clock cannot see a pruned key as still valid.
    let margin = l.idempotency_future_skew_secs.saturating_add(5) as f64;
    // Every statement binds the same parameters through `p`; each uses what it needs.
    let params =
        "WITH p AS (SELECT $1::bigint AS batch, $2::int AS days, $3::date AS period, $4::float8 AS margin) ";
    // `ctid = ANY(ARRAY(...))` runs the bounded select once and deletes only its rows (a TID
    // scan); `key IN (subquery)` planned a hash join over a scan of the whole table per batch.
    let statements: [(&str, &str); 9] = [
        (
            "idempotency_keys",
            "DELETE FROM idempotency_keys WHERE ctid = ANY(ARRAY(
               SELECT ctid FROM idempotency_keys, p
                 WHERE expires_at < now() - make_interval(secs => p.margin) LIMIT (SELECT batch FROM p)))",
        ),
        (
            "corpus_ingest_jobs_pending",
            "UPDATE corpus_ingest_jobs
                SET state = 'failed', pending_chunks = NULL, pending_vectors = NULL,
                    error_code = 'expired', error_message = 'Idempotency window expired before vector commit.',
                    updated_at = now()
              WHERE ctid = ANY(ARRAY(
               SELECT j.ctid FROM corpus_ingest_jobs j, p
                 WHERE j.state = 'embedded'
                   AND j.updated_at < now() - make_interval(secs => p.margin)
                   AND NOT EXISTS (SELECT 1 FROM idempotency_keys k WHERE k.request_id = j.request_id)
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "paid_operations",
            "DELETE FROM paid_operations WHERE ctid = ANY(ARRAY(
               SELECT o.ctid FROM paid_operations o, p
                 WHERE o.state IN ('settled', 'released_no_charge') AND o.period < p.period
                   AND COALESCE(o.finished_at, o.reserved_at) < now() - make_interval(days => p.days)
                   AND NOT EXISTS (SELECT 1 FROM idempotency_keys k WHERE k.request_id = o.request_id)
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "resource_requests",
            "DELETE FROM resource_requests WHERE ctid = ANY(ARRAY(
               SELECT q.ctid FROM resource_requests q, p
                 WHERE q.started_at < now() - make_interval(days => p.days)
                   AND NOT EXISTS (SELECT 1 FROM paid_operations o WHERE o.request_id = q.id)
                   AND NOT EXISTS (SELECT 1 FROM idempotency_keys k WHERE k.request_id = q.id)
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "guardrail_hits",
            "DELETE FROM guardrail_hits WHERE ctid = ANY(ARRAY(
               SELECT ctid FROM guardrail_hits, p
                 WHERE created_at < now() - make_interval(days => p.days)
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "guardrail_locks",
            "DELETE FROM guardrail_locks WHERE ctid = ANY(ARRAY(
               SELECT ctid FROM guardrail_locks, p
                 WHERE COALESCE(cleared_at, locked_until) < now() - make_interval(days => p.days)
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "threads",
            "DELETE FROM threads WHERE ctid = ANY(ARRAY(
               SELECT ctid FROM threads, p
                 WHERE updated_at < now() - make_interval(days => p.days)
                   AND (active_turn_id IS NULL OR active_turn_expires_at < now())
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "responses_detach",
            "UPDATE responses SET previous_response_id = NULL WHERE ctid = ANY(ARRAY(
               SELECT c.ctid FROM responses c
                 JOIN responses parent
                   ON parent.app_id = c.app_id
                  AND parent.principal_id = c.principal_id
                  AND parent.id = c.previous_response_id, p
                WHERE parent.created_at < now() - make_interval(days => p.days)
                ORDER BY c.id
                LIMIT (SELECT batch FROM p)
                  FOR UPDATE OF c SKIP LOCKED))",
        ),
        (
            "responses",
            "DELETE FROM responses WHERE ctid = ANY(ARRAY(
               SELECT r.ctid FROM responses r, p
                 WHERE r.created_at < now() - make_interval(days => p.days)
                   AND NOT EXISTS (
                       SELECT 1 FROM responses c
                        WHERE c.app_id = r.app_id
                          AND c.principal_id = r.principal_id
                          AND c.previous_response_id = r.id
                   )
                 ORDER BY r.id
                 LIMIT (SELECT batch FROM p)
                   FOR UPDATE SKIP LOCKED))",
        ),
    ];
    // Batches repeat until one comes back short, so the backlog drains however fast rows arrive;
    // each table stops after this long so one hourly run has a finite cost.
    const PRUNE_BUDGET: Duration = Duration::from_secs(120);
    for (table, sql) in statements {
        let sql = format!("{params}{sql}");
        let mut total = 0u64;
        let deadline = Instant::now() + PRUNE_BUDGET;
        loop {
            let q = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .bind(batch)
                .bind(days)
                .bind(period)
                .bind(margin);
            let r = q.execute(&kernel.db).await;
            match r {
                Ok(done) => {
                    total += done.rows_affected();
                    if done.rows_affected() < batch as u64 {
                        break;
                    }
                    if Instant::now() >= deadline {
                        tracing::warn!(
                            table,
                            "retention prune hit its time budget; the rest waits for the next run"
                        );
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(kind = %state::db_kind(&e), table, "retention prune failed");
                    break;
                }
            }
        }
        if total > 0 {
            tracing::info!(table, rows = total, "retention pruned");
        }
    }
}
