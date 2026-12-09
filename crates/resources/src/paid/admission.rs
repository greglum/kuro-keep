use axum::http::HeaderMap;
use kernel::{ApiError, ApiResult, Code, authz::Operation};
use sqlx::PgConnection;
use tokio::{sync::OwnedSemaphorePermit, time::Instant};

use super::{Paid, Route, Spec, Ticket, authorized, gate, key, route};
use crate::{
    accounting::{
        IdemKey, Reservation, Reserve, TOKENS_PER_MESSAGE, estimate_tokens, request_hash, reserve,
        text_tokens,
    },
    capabilities::Shape,
    config::{ModelConfig, ResourceConfig, model_timeout},
    connection,
    requests::{self, Admitted, Ask},
    state::{State, TpmDebit},
};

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
                .saturating_add(text_tokens([d.system_prompt().as_str()]))
                .saturating_add(TOKENS_PER_MESSAGE)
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
                    health_epoch: route.health_epoch,
                    model: model.clone(),
                    provider: route.provider,
                    request_hash: hash,
                    deadline: Instant::now()
                        .checked_add(model_timeout(&state.kernel, model))
                        .ok_or_else(|| ApiError::new(Code::Internal))?,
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
