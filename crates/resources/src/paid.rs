//! Paid admission shared by generate, embed, decide and the query embedding inside vector search.
//! Order: shutdown and queue gate, disk pressure, key window, then a transaction that
//! authorizes the paid operation, records the request and reserves; then a run slot,
//! dispatch intent, provider.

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
    connection,
    ledger::{self, Terminal},
    model::Provider,
    requests::{self, Admitted, Ask},
    state::State,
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
    /// The ticket, or (for a duplicate key) the original's status as the response. The
    /// duplicate request's own row is closed as `duplicate`; nothing is dispatched or replayed.
    /// The error is the finished response (boxed, as it is large) every caller returns as is,
    /// once per request.
    pub async fn ticket(self, db: &PgPool, this_request: Uuid) -> Result<Ticket, Box<Response>> {
        match self {
            Self::Go(t) => Ok(*t),
            Self::Duplicate { request_id, state } => {
                Err(Box::new(duplicate(db, this_request, request_id, &state).await))
            }
        }
    }
}

/// The answer to a repeated key: the original's status. The duplicate request's own row is closed
/// as `duplicate`; nothing is dispatched or replayed.
pub async fn duplicate(db: &PgPool, this_request: Uuid, original: Uuid, state: &str) -> Response {
    requests::finish(db, this_request, "duplicate").await;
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
}

/// Inside the caller's transaction: authorize `spec.op` on its resource for this app and
/// user, check the capability, resolve the connection, run `check` on the request's options,
/// build the provider client, then reserve. The caller commits only when this returns `Ok`.
pub async fn reserve_in(
    conn: &mut PgConnection,
    state: &State,
    ask: &Ask<'_>,
    key: &IdemKey,
    spec: Spec<'_>,
    check: impl FnOnce(&ModelConfig, Shape) -> ApiResult<()>,
    queue: OwnedSemaphorePermit,
) -> ApiResult<Paid> {
    reserve_with(conn, state, ask, None, key, spec, check, queue).await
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
    check: impl FnOnce(&ModelConfig, Shape) -> ApiResult<()>,
    queue: OwnedSemaphorePermit,
) -> ApiResult<Paid> {
    let same = |_: &&Admitted| ask.resource == spec.resource && ask.op == spec.op;
    let loaded;
    let (revision, cfg) = match admitted.filter(same) {
        Some(a) => (a.snapshot.resource_revision, &a.config),
        None => {
            let snap = authorize(conn, ask.principal, ask.app, spec.resource, spec.op).await?;
            let (_, cfg, caps) = load_revision(conn, spec.resource, snap.resource_revision).await?;
            if !caps.iter().any(|c| c == spec.op.as_str()) {
                return Err(ApiError::new(Code::UnsupportedCapability));
            }
            loaded = cfg;
            (snap.resource_revision, &loaded)
        }
    };
    let ResourceConfig::Model(model) = cfg else {
        return Err(ApiError::new(Code::UnsupportedCapability));
    };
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
    let (wire, shape) = connection::resolve(conn, model, state.kernel.config.dev_fixture_providers).await?;
    // Request options against this resource's capability matrix, before anything is reserved.
    check(model, shape)?;
    let provider = state
        .model_client(
            spec.resource,
            revision,
            &wire,
            model_timeout(&state.kernel, model),
        )
        .await?;
    let hash = request_hash(key, spec.op.as_str(), &spec.input_hash, spec.resource, revision);
    let r = Reserve {
        request_id: ask.ctx.id,
        app: ask.app,
        principal: ask.principal,
        resource: spec.resource,
        revision,
        operation: spec.op.as_str(),
        key,
        request_hash: hash.clone(),
        est_tokens: estimate_tokens(input_tokens, max_tokens),
        est_output: i64::from(max_tokens),
        pricing: model.pricing,
        flat_cost_micros: None,
    };
    Ok(match reserve(conn, r, &state.kernel).await? {
        Reservation::Duplicate { request_id, state } => Paid::Duplicate { request_id, state },
        Reservation::New => Paid::Go(Box::new(Ticket {
            request_id: ask.ctx.id,
            revision,
            model: model.clone(),
            provider,
            request_hash: hash,
            deadline: Instant::now() + model_timeout(&state.kernel, model),
            _queue: queue,
        })),
    })
}

/// Generate, embed and decide: gate, key, then one transaction that records the request, checks
/// the request's options (`check`) and reserves.
pub async fn admit(
    state: &State,
    ask: &Ask<'_>,
    headers: &HeaderMap,
    spec: Spec<'_>,
    check: impl FnOnce(&ModelConfig, Shape) -> ApiResult<()>,
) -> ApiResult<(Paid, Admitted)> {
    let queue = gate(state)?;
    let key = key(state, headers)?;
    let mut tx = state.kernel.db.begin().await?;
    let admitted = requests::admit_in(&mut tx, ask).await?;
    let paid = reserve_with(&mut tx, state, ask, Some(&admitted), &key, spec, check, queue).await?;
    tx.commit().await?;
    Ok((paid, admitted))
}

/// Wait for a run slot (bounded by the deadline), then persist dispatch intent. Nothing has
/// been sent on any failure here, so the hold is released with proof of no charge. A caller
/// that is already `gone` releases the same way. Returns the stable code on release.
pub async fn dispatch(
    state: &State,
    t: &Ticket,
    gone: impl Future<Output = ()>,
) -> Result<OwnedSemaphorePermit, Code> {
    let (db, id) = (&state.kernel.db, t.request_id);
    let slot = tokio::select! {
        biased;
        _ = gone => return Err(release(db, id, Code::Unavailable, "client_disconnect").await),
        _ = state.shutdown.cancelled() => return Err(release(db, id, Code::Unavailable, "unavailable").await),
        r = timeout_at(t.deadline, state.slots.clone().acquire_owned()) => match r {
            Ok(Ok(p)) => p,
            _ => return Err(release(db, id, Code::Overloaded, "overloaded").await),
        },
    };
    intend(db, id).await.map(|()| slot)
}

/// Persist dispatch intent, or release without charge (nothing has been sent).
pub async fn intend(db: &PgPool, id: Uuid) -> Result<(), Code> {
    match ledger::mark_dispatched(db, id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(release(db, id, Code::Conflict, "conflict").await),
        Err(e) => {
            tracing::error!(kind = %crate::state::db_kind(&e), "could not persist dispatch intent");
            Err(release(db, id, Code::Unavailable, "unavailable").await)
        }
    }
}

/// Release a hold that never reached a provider and close its request row with `outcome`.
pub async fn release(db: &PgPool, id: Uuid, code: Code, outcome: &str) -> Code {
    if ledger::finish(db, id, Terminal::NoCharge).await.is_err() {
        tracing::error!(request_id = %id, "could not release reservation");
    }
    requests::finish(db, id, outcome).await;
    code
}
