//! SQL, vector and model resources, paid-operation admission and accounting, SSE, the
//! operator resource and ledger API, and the app resource API.
//!
//! Server wiring: `init` before serving (it runs startup recovery), `prune` on a schedule,
//! and `shutdown` after the HTTP server stops accepting.

mod accounting;
mod admin_connections;
mod admin_corpus;
mod admin_export;
mod admin_ledger;
mod admin_mcp_grants;
mod admin_mcp_tools;
mod admin_mcp_upstreams;
mod admin_overview;
mod admin_principal_budgets;
mod admin_request_detail;
mod admin_resources;
mod admin_sql;
mod anthropic_gateway;
mod app_api;
#[doc(hidden)]
pub mod bench_support;
mod body;
mod capabilities;
mod config;
mod connection;
mod decide;
use kurokeep_egress as egress;
mod embed;
mod gateway_dispatch;
mod gateway_meta;
mod generate;
mod guardrails;
mod ingest;
mod ledger;
mod loader;
mod mcp;
mod mcp_discovery;
mod mcp_upstreams;
mod metrics;
mod model;
mod openai_gateway;
pub mod openapi;
mod paid;
mod process_metrics;
mod prompts;
mod requests;
mod responses_gateway;
mod retention;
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
pub use retention::prune;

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
        self.shutdown_fenced(grace, None).await;
    }

    /// Variant of [`Self::shutdown`] that fences the final `paid_operations` reconciliation on
    /// `fence` still holding its PostgreSQL advisory lock through commit.
    pub async fn shutdown_fenced(&self, grace: Duration, fence: Option<kernel::serve_fence::ServeFence>) {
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
        let tx_budget = grace.min(Duration::from_secs(5));
        match tokio::time::timeout(
            tx_budget,
            ledger::mark_open_unresolved(&self.state.kernel.db, "shutdown", fence, Some(tx_budget)),
        )
        .await
        {
            Ok(Ok(None)) => {
                tracing::warn!("skipping paid-operation shutdown reconciliation after serve lock loss")
            }
            Ok(Ok(Some(0))) => {}
            Ok(Ok(Some(n))) => {
                tracing::warn!(count = n, "open paid operations marked unresolved at shutdown")
            }
            Ok(Err(e)) => {
                tracing::error!(kind = %state::db_kind(&e), "could not mark open operations at shutdown")
            }
            Err(_) => {
                tracing::error!("timed out marking open operations unresolved at shutdown")
            }
        }
        self.state
            .telemetry
            .shutdown(grace.min(Duration::from_secs(5)))
            .await;
    }

    /// Abort startup cleanly before serving traffic, without issuing shutdown database writes
    /// that could outlive `grace`.
    pub async fn abort_startup(&self, grace: Duration) {
        self.state.tracker.close();
        self.state.shutdown.cancel();
        self.state
            .telemetry
            .shutdown(grace.min(Duration::from_millis(750)))
            .await;
    }

    #[doc(hidden)]
    pub fn trip_half_open_for_test(&self, resource_id: &str) {
        self.state.target_health.trip_half_open_for_test(resource_id);
    }
}

async fn run_recovery_step<T, E, Fut>(
    deadline: tokio::time::Instant,
    mut cancel: impl std::future::Future<Output = ()> + Unpin,
    fut: Fut,
) -> Result<Result<T, E>, String>
where
    Fut: std::future::Future<Output = Result<T, E>>,
{
    tokio::select! {
        biased;
        () = &mut cancel => Err("shutdown signal received during resource recovery".into()),
        res = tokio::time::timeout_at(deadline, fut) => match res {
            Ok(inner) => Ok(inner),
            Err(_) => Err("resource startup recovery timed out".into()),
        },
    }
}

async fn run_fenced_update(
    db: &sqlx::PgPool,
    fence: Option<kernel::serve_fence::ServeFence>,
    tx_timeout: Duration,
    sql: &'static str,
) -> Result<bool, sqlx::Error> {
    let Some(mut tx) = kernel::serve_fence::begin_fenced_tx(db, fence, Some(tx_timeout)).await? else {
        return Ok(false);
    };
    sqlx::query(sql).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(true)
}

/// Startup recovery, then the router and shutdown handle. Every paid operation still `reserved` or
/// `dispatched` belongs to a process that no longer exists, so it becomes `unresolved`
/// (`process_restart`) before anything is served. Nothing is redispatched. A request row still
/// `started` is closed as `process_restart` too: a hard stop (or a runtime torn down before an
/// `OpenRow` close ran) leaves it behind.
pub async fn init(kernel: Kernel) -> Result<(Router<Kernel>, Handle), String> {
    init_with_cancel(kernel, std::future::pending(), None, None).await
}

/// Variant of [`init`] whose startup recovery queries respect `shutdown_grace_secs` and any
/// outer `startup_deadline`, abort promptly when `cancel` resolves on server shutdown, and fence
/// writes on `fence`.
pub async fn init_with_cancel(
    kernel: Kernel,
    cancel: impl std::future::Future<Output = ()>,
    fence: Option<kernel::serve_fence::ServeFence>,
    startup_deadline: Option<tokio::time::Instant>,
) -> Result<(Router<Kernel>, Handle), String> {
    let grace = std::time::Duration::from_secs(kernel.config.limits.shutdown_grace_secs);
    let grace_deadline = tokio::time::Instant::now()
        .checked_add(grace)
        .ok_or_else(|| "shutdown_grace_secs exceeds supported deadline range".to_owned())?;
    let deadline = match startup_deadline {
        Some(d) => d.min(grace_deadline),
        None => grace_deadline,
    };
    if tokio::time::Instant::now() >= deadline {
        return Err("resource startup recovery timed out".into());
    }
    let left = || {
        deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(Duration::from_millis(1))
    };
    tokio::pin!(cancel);
    let recovered = run_recovery_step(
        deadline,
        cancel.as_mut(),
        ledger::mark_open_unresolved(&kernel.db, "process_restart", fence, Some(left())),
    )
    .await?
    .map_err(|e| format!("paid-operation recovery failed: {}", state::db_kind(&e)))?
    .ok_or_else(|| "serve lock lost during paid-operation recovery".to_owned())?;
    if recovered > 0 {
        tracing::warn!(
            count = recovered,
            "open paid operations marked unresolved after restart"
        );
    }
    // Like the paid-operation step above, this assumes one middleware per control database
    // (Compose runs one service; Kubernetes runs one replica with the Recreate strategy).
    match run_recovery_step(
        deadline,
        cancel.as_mut(),
        run_fenced_update(
            &kernel.db,
            fence,
            left(),
            "UPDATE resource_requests SET outcome = 'process_restart', finished_at = now(),
                    duration_ms = (extract(epoch FROM now() - started_at) * 1000)::bigint
              WHERE outcome = 'started'",
        ),
    )
    .await?
    {
        Ok(true) => {}
        Ok(false) => return Err("serve lock lost during resource request recovery".into()),
        Err(e) => {
            tracing::warn!(kind = %state::db_kind(&e), "could not close request rows left open by a restart");
        }
    }
    match run_recovery_step(
        deadline,
        cancel.as_mut(),
        run_fenced_update(
            &kernel.db,
            fence,
            left(),
            "UPDATE threads SET active_turn_id = NULL, active_turn_expires_at = NULL
              WHERE active_turn_id IS NOT NULL",
        ),
    )
    .await?
    {
        Ok(true) => {}
        Ok(false) => return Err("serve lock lost during thread lease recovery".into()),
        Err(e) => {
            tracing::warn!(kind = %state::db_kind(&e), "could not release thread turn leases left open by a restart");
        }
    }
    let telemetry = run_recovery_step(
        deadline,
        cancel.as_mut(),
        telemetry::Telemetry::init(&kernel.config.telemetry, kernel.config.dev_insecure_cookies),
    )
    .await??;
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
            &format!("{admin}/connections/{{id}}/test"),
            post(admin_connections::test),
        )
        .route(
            &format!("{admin}/mcp-upstreams"),
            get(admin_mcp_upstreams::list).post(admin_mcp_upstreams::create),
        )
        .route(
            &format!("{admin}/mcp-upstreams/{{id}}"),
            patch(admin_mcp_upstreams::patch).delete(admin_mcp_upstreams::remove),
        )
        .route(
            &format!("{admin}/mcp-upstreams/{{id}}/discover"),
            post(mcp_discovery::discover),
        )
        .route(
            &format!("{admin}/mcp-upstreams/{{id}}/sync"),
            post(mcp_discovery::sync),
        )
        .route(
            &format!("{admin}/mcp-upstreams/{{id}}/approve-tools"),
            post(admin_mcp_tools::approve_many),
        )
        .route(
            &format!("{admin}/mcp-upstreams/{{id}}/tools"),
            get(admin_mcp_tools::list),
        )
        .route(
            &format!("{admin}/mcp-upstreams/{{id}}/tools/{{tool}}"),
            patch(admin_mcp_tools::approve),
        )
        .route(
            &format!("{admin}/mcp-upstreams/{{id}}/grants"),
            get(admin_mcp_grants::list)
                .post(admin_mcp_grants::grant)
                .delete(admin_mcp_grants::revoke),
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
        .route(&format!("{admin}/overview"), get(admin_overview::get))
        .route(&format!("{admin}/requests"), get(admin_ledger::requests))
        .route(
            &format!("{admin}/requests/{{id}}"),
            get(admin_request_detail::get),
        )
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
        .route("/v1/messages/count_tokens", post(anthropic_gateway::count_tokens))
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn run_recovery_step_cancels_and_times_out() {
        let cancel = tokio::sync::Notify::new();
        let waiter = cancel.notified();
        tokio::pin!(waiter);
        cancel.notify_one();
        let started = Instant::now();
        let err = super::run_recovery_step(
            tokio::time::Instant::now() + Duration::from_secs(10),
            waiter,
            std::future::pending::<Result<(), &str>>(),
        )
        .await
        .expect_err("cancel stops blocked recovery step");
        assert!(err.contains("shutdown"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(1));

        let err = super::run_recovery_step(
            tokio::time::Instant::now() + Duration::from_millis(20),
            std::future::pending(),
            std::future::pending::<Result<(), &str>>(),
        )
        .await
        .expect_err("deadline stops stalled recovery step");
        assert!(err.contains("timed out"), "{err}");
    }
}
