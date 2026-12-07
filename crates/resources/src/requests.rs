//! Request admission and metadata. Every app operation runs `authorize` and records its
//! request row in one transaction; refusals are recorded afterwards. Rows hold metadata only.
//! CSRF for mutations is enforced by the access crate's session layer.

use kernel::{
    ApiError, ApiResult, Code,
    api_key::ApiKeyAuth,
    authz::{GrantSnapshot, Operation, authorize},
    context::{AppSession, RequestCtx},
};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    config::{ResourceConfig, load_revision},
    process_metrics::ProcessMetrics,
};

pub(crate) const UNKNOWN_RESOURCE: &str = "_unknown";

pub struct Admitted {
    pub snapshot: GrantSnapshot,
    pub release: Option<String>,
    pub config: ResourceConfig,
}

/// Who is asking for what. Built once per handler.
#[derive(Clone)]
pub struct Ask<'a> {
    pub ctx: &'a RequestCtx,
    pub app: &'a str,
    pub principal: Uuid,
    pub resource: &'a str,
    pub op: Operation,
    pub api_key_id: Option<Uuid>,
    pub key_monthly_budget_micros: Option<i64>,
    pub key_tpm_limit: Option<i32>,
    pub route_id: Option<&'a str>,
    pub parent_request_id: Option<Uuid>,
}

impl<'a> Ask<'a> {
    pub(crate) fn for_app_session(
        ctx: &'a RequestCtx,
        app: &'a AppSession,
        resource: &'a str,
        op: Operation,
    ) -> Self {
        Self {
            ctx,
            app: &app.app_id,
            principal: app.session.principal.id,
            resource,
            op,
            api_key_id: None,
            key_monthly_budget_micros: None,
            key_tpm_limit: None,
            route_id: None,
            parent_request_id: None,
        }
    }

    pub(crate) fn for_api_key(
        ctx: &'a RequestCtx,
        key: &'a ApiKeyAuth,
        resource: &'a str,
        op: Operation,
    ) -> Self {
        Self {
            ctx,
            app: &key.app_id,
            principal: key.principal.id,
            resource,
            op,
            api_key_id: Some(key.id),
            key_monthly_budget_micros: key.monthly_budget_micros,
            key_tpm_limit: key.tpm_limit,
            route_id: None,
            parent_request_id: None,
        }
    }
}

/// Authorize, check the revision's capabilities and record the request row, inside `conn`'s
/// transaction. The caller commits.
pub async fn admit_in(conn: &mut PgConnection, ask: &Ask<'_>) -> ApiResult<Admitted> {
    let snapshot = authorize(conn, ask.principal, ask.app, ask.resource, ask.op).await?;
    let (_, config, caps) = load_revision(conn, ask.resource, snapshot.resource_revision).await?;
    if !caps.iter().any(|c| c == ask.op.as_str()) {
        return Err(ApiError::new(Code::UnsupportedCapability));
    }
    let release = snapshot.active_release.clone();
    sqlx::query(
        "INSERT INTO resource_requests
           (id, app_id, release, principal_id, resource_id, resource_revision, operation, outcome,
            api_key_id, route_id, parent_request_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'started', $8, $9, $10)",
    )
    .bind(ask.ctx.id)
    .bind(ask.app)
    .bind(&release)
    .bind(ask.principal)
    .bind(ask.resource)
    .bind(snapshot.resource_revision)
    .bind(ask.op.as_str())
    .bind(ask.api_key_id)
    .bind(ask.route_id)
    .bind(ask.parent_request_id)
    .execute(&mut *conn)
    .await?;
    Ok(Admitted {
        snapshot,
        release,
        config,
    })
}

/// Admission for unpaid operations (SQL): one transaction, refusal recorded on failure.
pub async fn admit(db: &PgPool, metrics: &ProcessMetrics, ask: &Ask<'_>) -> ApiResult<Admitted> {
    let result = async {
        let mut tx = db.begin().await?;
        let admitted = admit_in(&mut tx, ask).await?;
        tx.commit().await?;
        Ok::<_, ApiError>(admitted)
    }
    .await;
    match result {
        Ok(a) => Ok(a),
        Err(e) => Err(refused(db, metrics, ask, e).await),
    }
}

/// Record a refused request (outside the rolled-back transaction) and return the error.
pub async fn refused(db: &PgPool, metrics: &ProcessMetrics, ask: &Ask<'_>, e: ApiError) -> ApiError {
    let outcome = e.code.as_str();
    let candidate = (kernel::id::is_valid_id(ask.resource)
        || ask
            .resource
            .strip_prefix("mcp:")
            .is_some_and(kernel::id::is_valid_id))
    .then_some(ask.resource);
    let recorded = sqlx::query_scalar::<_, String>(
        "WITH resolved AS (
             SELECT CASE
                 WHEN $4::text IS NOT NULL AND (
                     EXISTS (SELECT 1 FROM resources WHERE id = $4)
                     OR EXISTS (SELECT 1 FROM model_routes WHERE id = $4)
                     OR ($4 LIKE 'mcp:%' AND EXISTS (SELECT 1 FROM mcp_upstreams WHERE id = substr($4, 5)))
                 ) THEN $4 ELSE $8
             END AS resource_id
         )
         INSERT INTO resource_requests
           (id, app_id, principal_id, resource_id, operation, outcome, finished_at, duration_ms,
            api_key_id, route_id, parent_request_id)
         SELECT $1, $2, $3, resource_id, $5, $6, now(), 0, $7, $9, $10 FROM resolved
         ON CONFLICT (id) DO NOTHING
         RETURNING resource_id",
    )
    .bind(ask.ctx.id)
    .bind(ask.app)
    .bind(ask.principal)
    .bind(candidate)
    .bind(ask.op.as_str())
    .bind(outcome)
    .bind(ask.api_key_id)
    .bind(UNKNOWN_RESOURCE)
    .bind(ask.route_id)
    .bind(ask.parent_request_id)
    .fetch_optional(db)
    .await;
    match recorded {
        Ok(Some(recorded_resource)) => {
            metrics.record_request(ask.app, &recorded_resource, ask.op.as_str(), outcome);
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(kind = %crate::state::db_kind(&err), request_id = %ask.ctx.id, "could not record refused request");
        }
    }
    e
}

/// Close a request row once. `outcome` is `ok`, a stable error code, or a client-side reason
/// (`client_disconnect`, `slow_client`).
pub async fn finish(db: &PgPool, metrics: &ProcessMetrics, id: Uuid, outcome: &str) {
    finish_native(db, metrics, id, outcome, None).await;
}

/// As `finish`, also recording the provider's own finish reason (a plain token of at most 64
/// characters, checked by `model::Native::finish`).
pub async fn finish_native(
    db: &PgPool,
    metrics: &ProcessMetrics,
    id: Uuid,
    outcome: &str,
    native_finish: Option<&str>,
) {
    let r: Result<Option<(String, String, String)>, sqlx::Error> = sqlx::query_as(
        "UPDATE resource_requests
            SET outcome = $2, finished_at = now(), native_finish_reason = $3,
                duration_ms = (extract(epoch FROM now() - started_at) * 1000)::bigint
          WHERE id = $1 AND outcome = 'started'
      RETURNING app_id, resource_id, operation",
    )
    .bind(id)
    .bind(outcome)
    .bind(native_finish)
    .fetch_optional(db)
    .await;
    match r {
        Ok(Some((app_id, resource_id, operation))) => {
            metrics.record_request(&app_id, &resource_id, &operation, outcome);
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(kind = %crate::state::db_kind(&e), request_id = %id, "could not finish request row");
        }
    }
}

/// The outcome a request row gets when its handler is dropped before it answered. Inner
/// deadlines (the model and SQL timeouts) are set below the request timeout, so a drop almost
/// always means the client left; a request-timeout cut records the same.
pub const CLIENT_GONE: &str = "client_disconnect";

/// Closes an admitted request row as `client_disconnect` if the handler holding it is dropped
/// before `finish` or `disarm`. Create it as soon as the `started` row commits; its owner ends it
/// once, so no exit path clears a flag by hand. The close runs as a tracked task: graceful
/// shutdown drains those tasks, and a row a hard stop leaves `started` is closed as
/// `process_restart` at the next start (`crate::init`).
pub struct OpenRow {
    state: crate::state::State,
    id: Uuid,
    open: bool,
}

impl OpenRow {
    pub fn new(state: &crate::state::State, id: Uuid) -> Self {
        Self {
            state: state.clone(),
            id,
            open: true,
        }
    }

    /// Close the row with `outcome` (`ok` or a stable error code), unless it was handed off.
    pub async fn finish(mut self, outcome: &str) {
        if self.open {
            finish(&self.state.kernel.db, &self.state.metrics, self.id, outcome).await;
            self.open = false;
        }
    }

    /// Hand the row to a spawned owner task, which closes it whether or not anyone waits.
    pub fn disarm(&mut self) {
        self.open = false;
    }
}

impl Drop for OpenRow {
    fn drop(&mut self) {
        if self.open {
            let (db, metrics, id) = (self.state.kernel.db.clone(), self.state.metrics.clone(), self.id);
            self.state
                .tracker
                .spawn(async move { finish(&db, &metrics, id, CLIENT_GONE).await });
        }
    }
}
