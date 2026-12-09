#![deny(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::float_arithmetic,
    clippy::indexing_slicing
)]

//! Paid admission shared by generate, embed, decide and the query embedding inside vector search.
//! Order: shutdown and queue gate, disk pressure, key window, the provider route (outside any
//! transaction: it may wait on DNS and a credential read), then a transaction that authorizes
//! the paid operation, records the request and reserves; then a run slot, dispatch intent,
//! provider.

mod admission;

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
    sync::{OwnedSemaphorePermit, oneshot},
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    accounting::{IdemKey, parse_key},
    capabilities::Shape,
    config::{ModelConfig, ResourceConfig, load_revision, model_timeout},
    connection::{self, Settings},
    ledger::{self, DispatchIntent, Floor, Terminal},
    model::Provider,
    process_metrics::ProcessMetrics,
    requests::{self, Ask},
    state::State,
};

pub(crate) use admission::admit_with_key;
pub use admission::{admit_with_optional_key, reserve_in};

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
    pub health_epoch: crate::routing::health::HealthEpoch,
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
    health_epoch: crate::routing::health::HealthEpoch,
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
    let health_epoch = state.target_health.begin_attempt(spec.resource);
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
        health_epoch,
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

/// Wait for a run slot (bounded by the deadline) and persist dispatch intent without releasing.
pub async fn dispatch_or_err(
    state: &State,
    t: &Ticket,
    floor: Option<Floor>,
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
    match ledger::mark_dispatched(&state.kernel.db, id, floor).await {
        Ok(DispatchIntent::Marked) => {}
        Ok(DispatchIntent::Stale) => {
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

/// Result of attempting to release a paid hold before provider dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "callers must inspect confirmation before reporting or acting on a no-charge release"]
pub struct ReleaseOutcome {
    pub code: Code,
    pub outcome: &'static str,
    pub confirmed: bool,
}

/// Wait for a run slot and persist dispatch intent, attempting release on failure.
pub async fn dispatch(
    state: &State,
    t: &Ticket,
    floor: Option<Floor>,
    gone: impl Future<Output = ()>,
) -> Result<OwnedSemaphorePermit, ReleaseOutcome> {
    match dispatch_or_err(state, t, floor, gone).await {
        Ok(slot) => Ok(slot),
        Err((code, outcome)) => Err(release(state, t.request_id, code, outcome).await),
    }
}

/// Persist dispatch intent, or attempt to release the hold (nothing has been sent).
pub async fn intend(state: &State, id: Uuid) -> Result<(), ReleaseOutcome> {
    match ledger::mark_dispatched(&state.kernel.db, id, None).await {
        Ok(DispatchIntent::Marked) => Ok(()),
        Ok(DispatchIntent::Stale) => Err(release(state, id, Code::Conflict, "conflict").await),
        Err(e) => {
            tracing::error!(kind = %crate::state::db_kind(&e), "could not persist dispatch intent");
            Err(release(state, id, Code::Unavailable, "unavailable").await)
        }
    }
}

/// Spawn an owner task on `state.tracker` with a drop-cancelled pre-dispatch token.
/// Dropping this future cancels `gone`; once the owner starts sending, it completes and settles.
pub(crate) async fn run_tracked<T, Fut>(
    state: &State,
    own: impl FnOnce(State, CancellationToken) -> Fut,
    on_dropped: fn() -> ApiError,
) -> ApiResult<T>
where
    T: Send + 'static,
    Fut: Future<Output = ApiResult<T>> + Send + 'static,
{
    let gone = CancellationToken::new();
    let _caller = gone.clone().drop_guard();
    let (otx, orx) = oneshot::channel();
    let fut = own(state.clone(), gone);
    state.tracker.spawn(async move {
        let _ = otx.send(fut.await);
    });
    orx.await.map_err(|_| on_dropped())?
}

/// Attempt to release a hold before provider dispatch. Record `unavailable` if release is unconfirmed.
pub async fn release(state: &State, id: Uuid, code: Code, outcome: &'static str) -> ReleaseOutcome {
    let db = &state.kernel.db;
    let finish = ledger::finish_and_record(db, &state.metrics, id, Terminal::NoCharge).await;
    let (code, outcome) = if finish.confirmed {
        (code, outcome)
    } else {
        tracing::error!(request_id = %id, "could not confirm reservation release");
        (Code::Unavailable, Code::Unavailable.as_str())
    };
    requests::finish(db, &state.metrics, id, outcome).await;
    ReleaseOutcome {
        code,
        outcome,
        confirmed: finish.confirmed,
    }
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
