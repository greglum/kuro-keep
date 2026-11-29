//! Paid admission shared by generate, embed, decide and the query embedding inside vector search.
//! Order: shutdown and queue gate, disk pressure, key window, the provider route (outside any
//! transaction: it may wait on DNS and a credential read), then a transaction that authorizes
//! the paid operation, records the request and reserves; then a run slot, dispatch intent,
//! provider.

use std::{future::Future, sync::Arc};

use axum::{
    Json,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult, Code, Kernel,
    authz::{Operation, authorize},
};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use tokio::{
    sync::OwnedSemaphorePermit,
    time::{Instant, timeout_at},
};
use uuid::Uuid;

use crate::{
    accounting::{
        IdemKey, Reservation, Reserve, TOKENS_PER_MESSAGE, estimate_tokens, parse_key, request_hash, reserve,
        text_tokens,
    },
    capabilities::Shape,
    config::{ModelConfig, ResourceConfig, load_revision, model_timeout},
    connection::{self, Settings},
    ledger::{self, Terminal},
    model::Provider,
    process_metrics::ProcessMetrics,
    requests::{self, Admitted, Ask},
    state::{State, TpmDebit},
};

/// Refuse new paid work when shutting down, when the bounded queue is full, or when the
/// artifacts disk is below its free-space floor. The permit is held for the request's life.
pub fn gate(state: &State) -> ApiResult<OwnedSemaphorePermit> {
    if state.shutdown.is_cancelled() || state.tracker.is_closed() {
        return Err(ApiError::new(Code::Unavailable));
    }
    let permit = state
        .queue
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::new(Code::Overloaded))?;
    if storage_pressure(&state.kernel) {
        return Err(ApiError::new(Code::StoragePressure));
    }
    Ok(permit)
}

fn storage_pressure(kernel: &Kernel) -> bool {
    match rustix::fs::statvfs(&kernel.config.artifacts_dir) {
        Ok(s) => s.f_bavail.saturating_mul(s.f_frsize) < kernel.config.limits.min_free_disk_bytes,
        Err(e) => {
            tracing::warn!(
                errno = e.raw_os_error(),
                "cannot read free disk space; refusing paid work"
            );
            true
        }
    }
}

/// The idempotency key from the request headers, checked against its window.
pub fn key(state: &State, headers: &HeaderMap) -> ApiResult<IdemKey> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let header = headers.get("idempotency-key").and_then(|v| v.to_str().ok());
    parse_key(header, &state.kernel, now)
}

/// Everything an owner task needs to dispatch one paid operation.
pub struct Ticket {
    pub request_id: Uuid,
    pub trace: kernel::trace_context::TraceContext,
    pub app_id: String,
    pub resource_id: String,
    pub revision: i32,
    pub model: ModelConfig,
    pub provider: Arc<Provider>,
    pub request_hash: String,
    pub deadline: Instant,
    pub _queue: OwnedSemaphorePermit,
}

pub enum Paid {
    Go(Box<Ticket>),
    Duplicate { request_id: Uuid, state: String },
}

impl Paid {
    /// Return the ticket or close the current request and return the duplicate receipt.
    pub async fn ticket(self, state: &State, this_request: Uuid) -> Result<Ticket, Box<Response>> {
        match self {
            Self::Go(t) => Ok(*t),
            Self::Duplicate { request_id, state: s } => Err(Box::new(
                duplicate(&state.kernel.db, &state.metrics, this_request, request_id, &s).await,
            )),
        }
    }
}

/// The answer to a repeated key: the original's status. The duplicate request's own row is closed
/// as `duplicate`; nothing is dispatched or replayed.
pub async fn duplicate(
    db: &PgPool,
    metrics: &ProcessMetrics,
    this_request: Uuid,
    original: Uuid,
    state: &str,
) -> Response {
    requests::finish(db, metrics, this_request, "duplicate").await;
    let body = json!({ "duplicate": true, "request_id": original, "billing_state": state });
    Json(body).into_response()
}

/// What is being paid for: `op` on `resource`, with the request's input hash and estimate.
pub struct Spec<'a> {
    pub resource: &'a str,
    pub op: Operation,
    pub input_hash: String,
    /// The request's input estimate (`accounting::chat_tokens` or `text_tokens`).
    pub input_tokens: i64,
    pub max_tokens: u32,
    /// Optional stable scope (e.g. a model route alias) for idempotency hashing across failover targets.
    pub idempotency_scope: Option<&'a str>,
    /// Prior failed-no-charge request id whose idempotency row may transfer atomically to this attempt.
    pub failover_from: Option<Uuid>,
    /// Deferred non-blocking guardrail hits persisted atomically inside the winning reservation tx.
    pub pending_hits: Option<&'a crate::guardrails::prepared::PendingInputHits>,
}

/// The provider side of one paid admission, resolved before its transaction opens, so the
/// pricing exemption's DNS lookup (up to 2 s) and the client build (a credential read on a cache
/// miss) never run while a control connection is held.
pub struct Route {
    routed: Routed,
    provider: Arc<Provider>,
}

/// What `route` resolved the provider client for.
struct Routed {
    revision: i32,
    /// The connection's settings then; `None` for an inline provider.
    connection: Option<Settings>,
}

impl Routed {
    /// Inside the admission transaction: the model revision is the one routed (revisions never
    /// change once written, so the same number means the same configuration the route was
    /// resolved and checked for), and its connection, `now`, is still enabled with the settings
    /// the client was built from. Otherwise an operator edit landed in between: `conflict`.
    fn holds(&self, revision: i32, now: Option<&connection::Row>) -> ApiResult<()> {
        let same_connection = match &self.connection {
            None => true,
            Some(s) => now.is_some_and(|row| row.enabled && row.settings() == *s),
        };
        if revision != self.revision || !same_connection {
            return Err(ApiError::with_message(
                Code::Conflict,
                "The model resource or its connection changed during admission. Retry the request.",
            ));
        }
        Ok(())
    }
}

/// Authorize `spec.op` on its resource for this app and user, check the capability, resolve the
/// connection, run `check` on the request's options and get the provider client. Each database
/// read returns its connection before the next step. The transaction authorizes again and
/// refuses with `conflict` if the resource's revision moved or its connection changed in between
/// (`Routed::holds`).
pub async fn route(
    state: &State,
    ask: &Ask<'_>,
    spec: &Spec<'_>,
    check: impl FnOnce(&ModelConfig, Shape) -> ApiResult<()>,
) -> ApiResult<Route> {
    let (revision, cfg) = authorized(&mut *state.kernel.db.acquire().await?, ask, spec).await?;
    let ResourceConfig::Model(model) = &cfg else {
        return Err(ApiError::new(Code::UnsupportedCapability));
    };
    let (wire, shape, connection) =
        connection::resolve(&state.kernel.db, model, state.kernel.config.dev_fixture_providers).await?;
    // Request options against this resource's capability matrix, before anything is reserved.
    check(model, shape)?;
    let timeout = model_timeout(&state.kernel, model);
    let provider = state
        .model_client(spec.resource, revision, &wire, timeout)
        .await?;
    Ok(Route {
        routed: Routed { revision, connection },
        provider,
    })
}

/// `spec.op` authorized on `spec.resource` for this app and user, with the revision it saw.
async fn authorized(
    conn: &mut PgConnection,
    ask: &Ask<'_>,
    spec: &Spec<'_>,
) -> ApiResult<(i32, ResourceConfig)> {
    let snap = authorize(conn, ask.principal, ask.app, spec.resource, spec.op).await?;
    let (_, cfg, caps) = load_revision(conn, spec.resource, snap.resource_revision).await?;
    if !caps.iter().any(|c| c == spec.op.as_str()) {
        return Err(ApiError::new(Code::UnsupportedCapability));
    }
    Ok((snap.resource_revision, cfg))
}

/// Inside the caller's transaction: authorize `spec.op` on its resource for this app and
/// user, confirm `route` was resolved for the same revision, then reserve. The caller resolves
/// `route` before opening the transaction and commits only when this returns `Ok`, then calls
/// `TpmDebit::commit` on any returned provisional debit.
pub async fn reserve_in(
    conn: &mut PgConnection,
    state: &State,
    ask: &Ask<'_>,
    key: &IdemKey,
    spec: Spec<'_>,
    route: Route,
    queue: OwnedSemaphorePermit,
) -> ApiResult<(Paid, Option<TpmDebit>)> {
    reserve_with(conn, state, ask, None, key, spec, route, queue).await
}

/// `reserve_in`, given this transaction's admission (`requests::admit_in`). When the admission
/// already authorized `spec.op` on `spec.resource` and checked that capability, its grant
/// snapshot and revision are used instead of reading them again, so the request row and the
/// reservation name the same revision.
#[allow(clippy::too_many_arguments)] // `reserve_in`'s arguments and the admission.
async fn reserve_with(
    conn: &mut PgConnection,
    state: &State,
    ask: &Ask<'_>,
    admitted: Option<&Admitted>,
    key: &IdemKey,
    spec: Spec<'_>,
    route: Route,
    queue: OwnedSemaphorePermit,
) -> ApiResult<(Paid, Option<TpmDebit>)> {
    let same = |_: &&Admitted| ask.resource == spec.resource && ask.op == spec.op;
    let loaded;
    let (revision, cfg) = match admitted.filter(same) {
        Some(a) => (a.snapshot.resource_revision, &a.config),
        None => {
            let (revision, cfg) = authorized(conn, ask, &spec).await?;
            loaded = cfg;
            (revision, &loaded)
        }
    };
    let ResourceConfig::Model(model) = cfg else {
        return Err(ApiError::new(Code::UnsupportedCapability));
    };
    let now = match (&route.routed.connection, &model.connection) {
        (Some(_), Some(id)) => connection::load(conn, id).await?,
        _ => None,
    };
    route.routed.holds(revision, now.as_ref())?;
    // A decision's output cap and prompt come from the resource, so its estimate is known only
    // once the revision is loaded. A decide call on a revision without a decide configuration
    // is refused here, before anything is reserved.
    let (max_tokens, input_tokens) = match (spec.op, &model.decide) {
        (Operation::ModelDecide, Some(d)) => (
            d.max_tokens(state.kernel.config.limits.model_max_output_tokens),
            // The system instruction is one more message; the schema goes out with it.
            spec.input_tokens
                .saturating_add(text_tokens([d.system_prompt().as_str()]) + TOKENS_PER_MESSAGE)
                .saturating_add(text_tokens([d.response_schema().schema.to_string().as_str()])),
        ),
        (Operation::ModelDecide, None) => return Err(ApiError::new(Code::UnsupportedCapability)),
        _ => (spec.max_tokens, spec.input_tokens),
    };
    let hash = match spec.idempotency_scope {
        Some(scope) => request_hash(key, spec.op.as_str(), &spec.input_hash, scope, 0),
        None => request_hash(key, spec.op.as_str(), &spec.input_hash, spec.resource, revision),
    };
    let est_tokens = estimate_tokens(input_tokens, max_tokens);
    let failover_from = spec.failover_from;
    let r = Reserve {
        request_id: ask.ctx.id,
        app: ask.app,
        principal: ask.principal,
        resource: spec.resource,
        revision,
        operation: spec.op.as_str(),
        key,
        request_hash: hash.clone(),
        est_tokens,
        est_output: i64::from(max_tokens),
        pricing: model.pricing,
        flat_cost_micros: None,
        api_key_id: ask.api_key_id,
        key_monthly_budget_micros: ask.key_monthly_budget_micros,
        failover_from,
    };
    Ok(match reserve(conn, r, &state.kernel).await? {
        Reservation::Duplicate { request_id, state } => (Paid::Duplicate { request_id, state }, None),
        Reservation::New => {
            let tpm_debit = if failover_from.is_none()
                && let (Some(key_id), Some(tpm)) = (ask.api_key_id, ask.key_tpm_limit)
            {
                state.debit_key_tpm(key_id, tpm, est_tokens)?
            } else {
                None
            };
            (
                Paid::Go(Box::new(Ticket {
                    request_id: ask.ctx.id,
                    trace: ask.ctx.trace.clone(),
                    app_id: ask.app.to_owned(),
                    resource_id: spec.resource.to_owned(),
                    revision,
                    model: model.clone(),
                    provider: route.provider,
                    request_hash: hash,
                    deadline: Instant::now() + model_timeout(&state.kernel, model),
                    _queue: queue,
                })),
                tpm_debit,
            )
        }
    })
}

/// Same as `admit_with_key`, synthesizing a per-request idempotency key when no `Idempotency-Key`
/// header is present (used by OpenAI-compatible gateway routes).
pub async fn admit_with_optional_key(
    state: &State,
    ask: &Ask<'_>,
    headers: &HeaderMap,
    spec: Spec<'_>,
    check: impl FnOnce(&ModelConfig, Shape) -> ApiResult<()>,
) -> ApiResult<(Paid, Admitted)> {
    let key = if headers.contains_key("idempotency-key") {
        key(state, headers)?
    } else {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        IdemKey {
            raw: format!("v1.{now}.{}", ask.ctx.id.simple()),
            issued: now,
        }
    };
    admit_with_key(state, ask, &key, spec, check).await
}

pub(crate) async fn admit_with_key(
    state: &State,
    ask: &Ask<'_>,
    key: &IdemKey,
    spec: Spec<'_>,
    check: impl FnOnce(&ModelConfig, Shape) -> ApiResult<()>,
) -> ApiResult<(Paid, Admitted)> {
    let queue = gate(state)?;
    let route = route(state, ask, &spec, check).await?;
    let pending_hits = spec.pending_hits;
    let mut tx = state.kernel.db.begin().await?;
    let admitted = requests::admit_in(&mut tx, ask).await?;
    let (paid, tpm_debit) =
        reserve_with(&mut tx, state, ask, Some(&admitted), key, spec, route, queue).await?;
    if let (Paid::Go(ticket), Some(hits)) = (&paid, pending_hits) {
        hits.record_in(&mut tx, ticket.request_id, ask.app, ask.principal, ask.api_key_id)
            .await?;
    }
    tx.commit().await?;
    if let (Paid::Go(_), Some(hits)) = (&paid, pending_hits) {
        hits.record_metrics(&state.metrics);
    }
    if let Some(debit) = tpm_debit {
        debit.commit();
    }
    Ok((paid, admitted))
}

/// Wait for a run slot (bounded by the deadline) and persist dispatch intent without releasing.
pub async fn dispatch_or_err(
    state: &State,
    t: &Ticket,
    gone: impl Future<Output = ()>,
) -> Result<OwnedSemaphorePermit, (Code, &'static str)> {
    let id = t.request_id;
    tokio::pin!(gone);
    let slot = tokio::select! {
        biased;
        _ = &mut gone => return Err((Code::Unavailable, "client_disconnect")),
        _ = state.shutdown.cancelled() => return Err((Code::Unavailable, "unavailable")),
        r = timeout_at(t.deadline, state.slots.clone().acquire_owned()) => match r {
            Ok(Ok(p)) => p,
            _ => return Err((Code::Overloaded, "overloaded")),
        },
    };
    match ledger::mark_dispatched(&state.kernel.db, id).await {
        Ok(true) => {}
        Ok(false) => {
            drop(slot);
            return Err((Code::Conflict, "conflict"));
        }
        Err(e) => {
            tracing::error!(kind = %crate::state::db_kind(&e), "could not persist dispatch intent");
            drop(slot);
            return Err((Code::Unavailable, "unavailable"));
        }
    }
    // Re-check cancellation and shutdown once dispatch intent commits: nothing has been sent to
    // the provider yet, so a client that left while waiting on the DB row lock still releases
    // without charge (`dispatched -> released_no_charge`).
    tokio::select! {
        biased;
        _ = &mut gone => {
            drop(slot);
            Err((Code::Unavailable, "client_disconnect"))
        }
        _ = state.shutdown.cancelled() => {
            drop(slot);
            Err((Code::Unavailable, "unavailable"))
        }
        () = std::future::ready(()) => Ok(slot),
    }
}

/// Wait for a run slot and persist dispatch intent, releasing without charge on failure.
pub async fn dispatch(
    state: &State,
    t: &Ticket,
    gone: impl Future<Output = ()>,
) -> Result<OwnedSemaphorePermit, Code> {
    match dispatch_or_err(state, t, gone).await {
        Ok(slot) => Ok(slot),
        Err((code, outcome)) => Err(release(state, t.request_id, code, outcome).await),
    }
}

/// Persist dispatch intent, or release without charge (nothing has been sent).
pub async fn intend(state: &State, id: Uuid) -> Result<(), Code> {
    match ledger::mark_dispatched(&state.kernel.db, id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(release(state, id, Code::Conflict, "conflict").await),
        Err(e) => {
            tracing::error!(kind = %crate::state::db_kind(&e), "could not persist dispatch intent");
            Err(release(state, id, Code::Unavailable, "unavailable").await)
        }
    }
}

/// Release a hold that never reached a provider and close its request row with `outcome`.
pub async fn release(state: &State, id: Uuid, code: Code, outcome: &str) -> Code {
    let db = &state.kernel.db;
    if ledger::finish(db, id, Terminal::NoCharge).await.is_err() {
        tracing::error!(request_id = %id, "could not release reservation");
    }
    requests::finish(db, &state.metrics, id, outcome).await;
    code
}

#[cfg(test)]
mod tests {
    use super::Routed;
    use crate::connection::{Auth, Protocol, Row};

    fn row() -> Row {
        Row {
            id: "c".into(),
            display_name: "C".into(),
            protocol: Protocol::OpenaiCompatible,
            preset: None,
            base_url: Some("http://10.0.0.5/v1".into()),
            region: None,
            api_version: None,
            auth: sqlx::types::Json(Auth::default()),
            allow_private_network: true,
            enabled: true,
        }
    }

    /// An edit between the route and the admission transaction refuses the call: a new model
    /// revision, or a connection disabled, removed or pointed elsewhere. A rename does not.
    #[test]
    fn admission_refuses_a_route_an_edit_overtook() {
        let routed = Routed {
            revision: 3,
            connection: Some(row().settings()),
        };
        let code = |revision, now: Option<Row>| {
            routed
                .holds(revision, now.as_ref())
                .err()
                .map(|e| e.code.as_str().to_owned())
        };
        assert_eq!(code(3, Some(row())), None);
        let renamed = Row {
            display_name: "Renamed".into(),
            ..row()
        };
        assert_eq!(code(3, Some(renamed)), None);
        let conflict = Some("conflict".to_owned());
        assert_eq!(code(4, Some(row())), conflict, "new revision");
        assert_eq!(code(3, None), conflict, "connection removed");
        let disabled = Row {
            enabled: false,
            ..row()
        };
        assert_eq!(code(3, Some(disabled)), conflict);
        let moved = Row {
            base_url: Some("http://10.0.0.6/v1".into()),
            ..row()
        };
        assert_eq!(code(3, Some(moved)), conflict);
        let inline = Routed {
            revision: 3,
            connection: None,
        };
        assert!(inline.holds(3, None).is_ok());
        assert!(inline.holds(2, None).is_err());
    }
}
