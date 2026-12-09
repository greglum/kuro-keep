//! Operator ledger routes: request metadata, usage, budgets, unresolved operations and
//! audited reconciliation. Only reconciliation resolves `unresolved` without provider usage.

use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Body, Code, Params, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    id::{ID_RULE, is_valid_id},
    optional_sql as optional, page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    accounting::cost_micros,
    admin_export::is_valid_outcome,
    config::{ResourceConfig, load_revision},
    ledger::{self, Reconcile},
    requests::UNKNOWN_RESOURCE,
    state::State,
};

pub(crate) const REQUEST_RESOURCE_RULE: &str = "Use a resource ID, mcp:<upstream-id>, or _unknown.";

pub(crate) fn is_valid_request_resource(res: &str) -> bool {
    res == UNKNOWN_RESOURCE || is_valid_id(res) || res.strip_prefix("mcp:").is_some_and(is_valid_id)
}

#[derive(Deserialize)]
pub struct RequestsQuery {
    app: Option<String>,
    resource: Option<String>,
    outcome: Option<String>,
    limit: Option<i64>,
    cursor: Option<Uuid>,
}

#[utoipa::path(get, path = "/api/v1/admin/requests", tag = "ledger", responses((status = 200, description = "Paged request records", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn requests(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<RequestsQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(app) = q.app.as_deref()
        && !is_valid_id(app)
    {
        return Err(ApiError::validation(format!("app query parameter: {ID_RULE}")));
    }
    if let Some(res) = q.resource.as_deref()
        && !is_valid_request_resource(res)
    {
        return Err(ApiError::validation(REQUEST_RESOURCE_RULE));
    }
    if let Some(outcome) = q.outcome.as_deref()
        && !is_valid_outcome(outcome)
    {
        return Err(ApiError::validation(
            "outcome must be 1-64 lowercase letters, digits, or underscores.",
        ));
    }
    let limit = page_limit(q.limit);
    let sql = format!(
        "SELECT q.id, jsonb_build_object(
                  'id', q.id, 'app_id', q.app_id, 'release', q.release, 'principal_id', q.principal_id,
                  'api_key_id', q.api_key_id, 'api_key_prefix', k.key_prefix,
                  'resource_id', q.resource_id, 'resource_revision', q.resource_revision,
                  'operation', q.operation, 'outcome', q.outcome, 'started_at', q.started_at,
                  'duration_ms', q.duration_ms, 'billing_state', p.state,
                  'native_finish_reason', q.native_finish_reason)
           FROM resource_requests q
           LEFT JOIN paid_operations p ON p.request_id = q.id
           LEFT JOIN api_keys k ON k.id = q.api_key_id
          WHERE {} AND {} AND {} AND {}
          ORDER BY q.id DESC LIMIT $5",
        optional(q.app.is_some(), "q.app_id = $1", "$1::text IS NULL"),
        optional(q.resource.is_some(), "q.resource_id = $2", "$2::text IS NULL"),
        optional(q.outcome.is_some(), "q.outcome = $3", "$3::text IS NULL"),
        optional(q.cursor.is_some(), "q.id < $4", "$4::uuid IS NULL"),
    );
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .persistent(false)
        .bind(q.app)
        .bind(q.resource)
        .bind(q.outcome)
        .bind(q.cursor)
        .bind(limit)
        .fetch_all(&state.kernel.db)
        .await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.0))
        .flatten();
    Ok(Json(
        json!({ "items": rows.into_iter().map(|r| r.1).collect::<Vec<_>>(), "next_cursor": next }),
    ))
}

#[derive(Deserialize)]
pub struct UsageQuery {
    app: Option<String>,
}

#[utoipa::path(get, path = "/api/v1/admin/usage", tag = "ledger", responses((status = 200, description = "Usage per app", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn usage(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<UsageQuery>,
) -> ApiResult<Json<Value>> {
    let apps: Vec<String> = match q.app {
        Some(a) => vec![a],
        None => {
            sqlx::query_scalar("SELECT id FROM apps ORDER BY id LIMIT 200")
                .fetch_all(&state.kernel.db)
                .await?
        }
    };
    let items = ledger::usage_summaries(&state.kernel.db, &apps).await?;
    Ok(Json(json!({ "items": items })))
}

#[utoipa::path(get, path = "/api/v1/admin/budgets/{app}", tag = "ledger", params(("app" = String, Path)), responses((status = 200, description = "The app allowance", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn get_budget(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    _op: Operator,
    PathArgs(app): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    let v: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('app_id', app_id, 'token_limit', token_limit, 'cost_limit_micros', cost_limit_micros,
                                   'max_concurrent', max_concurrent, 'period', 'monthly_utc', 'updated_at', updated_at)
           FROM app_budgets WHERE app_id = $1",
    )
    .bind(&app)
    .fetch_optional(&state.kernel.db)
    .await?;
    v.map(Json).ok_or_else(|| ctx.err(Code::NotFound))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetBody {
    token_limit: i64,
    cost_limit_micros: Option<i64>,
    max_concurrent: i32,
}

#[utoipa::path(put, path = "/api/v1/admin/budgets/{app}", tag = "ledger", params(("app" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "The app allowance", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn put_budget(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(app): PathArgs<String>,
    Body(b): Body<BudgetBody>,
) -> ApiResult<Json<Value>> {
    if b.token_limit < 0 || b.cost_limit_micros.is_some_and(|c| c < 0) || b.max_concurrent < 1 {
        return Err(ctx.err(Code::ValidationFailed));
    }
    let mut tx = state.kernel.db.begin().await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM apps WHERE id = $1)")
        .bind(&app)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Err(ctx.err(Code::NotFound));
    }
    sqlx::query(
        "INSERT INTO app_budgets (app_id, token_limit, cost_limit_micros, max_concurrent, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5, now())
         ON CONFLICT (app_id) DO UPDATE SET token_limit = $2, cost_limit_micros = $3, max_concurrent = $4,
                                            updated_by = $5, updated_at = now()",
    )
    .bind(&app)
    .bind(b.token_limit)
    .bind(b.cost_limit_micros)
    .bind(b.max_concurrent)
    .bind(op.principal.id)
    .execute(&mut *tx)
    .await?;
    let detail = json!({ "token_limit": b.token_limit, "cost_limit_micros": b.cost_limit_micros, "max_concurrent": b.max_concurrent });
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "budget.update",
            ("app", &app),
            detail.clone(),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "app_id": app, "budget": detail })))
}

#[derive(Deserialize)]
pub struct OperationsQuery {
    state: Option<String>,
    limit: Option<i64>,
    cursor: Option<Uuid>,
}

#[utoipa::path(get, path = "/api/v1/admin/operations", tag = "ledger", responses((status = 200, description = "Paid operations in a state", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn operations(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<OperationsQuery>,
) -> ApiResult<Json<Value>> {
    let limit = page_limit(q.limit);
    let filter = q.state.as_deref().unwrap_or("unresolved");
    let sql = format!(
        "SELECT request_id, to_jsonb(p) - 'reconciled_by' - 'recovery_tokens' - 'recovery_cost_micros' FROM paid_operations p
          WHERE state = $1 AND {}
          ORDER BY request_id DESC LIMIT $3",
        optional(q.cursor.is_some(), "request_id < $2", "$2::uuid IS NULL"),
    );
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(filter)
        .bind(q.cursor)
        .bind(limit)
        .fetch_all(&state.kernel.db)
        .await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.0))
        .flatten();
    Ok(Json(
        json!({ "items": rows.into_iter().map(|r| r.1).collect::<Vec<_>>(), "next_cursor": next }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileBody {
    to: String,
    reason: String,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cost_micros: Option<i64>,
}

/// Move one `unresolved` operation to `settled` (with usage) or `released_no_charge`.
#[utoipa::path(post, path = "/api/v1/admin/operations/{id}/reconcile", tag = "ledger", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "The reconciled state", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn reconcile(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<Uuid>,
    Body(b): Body<ReconcileBody>,
) -> ApiResult<Json<Value>> {
    let actor = op.principal.id;
    let reason = b.reason.trim();
    let valid = !reason.is_empty()
        && reason.chars().count() <= 500
        && match b.to.as_str() {
            "settled" => {
                b.input_tokens.is_some_and(|n| n >= 0)
                    && b.output_tokens.is_some_and(|n| n >= 0)
                    && b.cost_micros.is_none_or(|c| c >= 0)
            }
            "released_no_charge" => {
                b.input_tokens.is_none() && b.output_tokens.is_none() && b.cost_micros.is_none()
            }
            _ => false,
        };
    let db = &state.kernel.db;
    let target = id.to_string();
    let (action, target) = ("operation.reconcile", ("paid_operation", target.as_str()));
    if !valid {
        let detail = json!({ "code": "validation_failed" });
        audit::refused(db, actor, ctx.id, action, target, detail).await;
        return Err(ApiError::validation(
            "reconcile needs to, a reason (1-500 chars) and usage when settling",
        ));
    }
    let mut tx = db.begin().await?;
    // Settling a priced operation without a stated cost derives it: a model from the recorded
    // revision's token pricing, a managed search from its `micros_per_query`, anything else from
    // the reservation's own estimate. A reconciled obligation never counts as free against a cost
    // limit or the deployment ceiling.
    let mut cost = b.cost_micros;
    if b.to == "settled" && cost.is_none() {
        let row: Option<(String, i32, Option<i64>)> = sqlx::query_as(
            "SELECT resource_id, resource_revision, est_cost_micros FROM paid_operations
              WHERE request_id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((resource, revision, estimate)) = row {
            let (input, output) = (b.input_tokens.unwrap_or(0), b.output_tokens.unwrap_or(0));
            cost = match load_revision(&mut tx, &resource, revision).await?.1 {
                ResourceConfig::Model(m) => match m.pricing {
                    Some(p) if p.has_specialized_rates() => {
                        drop(tx);
                        audit::refused(
                            db,
                            actor,
                            ctx.id,
                            action,
                            target,
                            json!({ "code": "validation_failed" }),
                        )
                        .await;
                        return Err(ApiError::validation(
                            "cost_micros is required to reconcile a model with specialized cache or reasoning rates",
                        )
                        .field("/cost_micros")
                        .fix("Provide cost_micros from the provider bill for this operation."));
                    }
                    Some(p) => Some(cost_micros(&p, input, output)),
                    None => estimate,
                },
                ResourceConfig::Vector(v) if v.micros_per_query.is_some() => v.micros_per_query,
                _ => estimate,
            };
        }
    }
    // Validation above: `settled` carries both token counts, `released_no_charge` none.
    let to = match (b.to.as_str(), b.input_tokens, b.output_tokens) {
        ("settled", Some(input), Some(output)) => Reconcile::Settled { input, output, cost },
        _ => Reconcile::NoCharge,
    };
    let reconciled = ledger::reconcile(&mut *tx, id, to, actor, reason).await?;
    if !reconciled.changed {
        drop(tx);
        audit::refused(db, actor, ctx.id, action, target, json!({ "code": "conflict" })).await;
        return Err(ApiError::with_message(
            Code::Conflict,
            "Only an unresolved operation can be reconciled.",
        ));
    }
    let detail = json!({ "to": b.to, "reason": reason, "input_tokens": b.input_tokens,
                         "output_tokens": b.output_tokens, "cost_micros": cost });
    audit::record(&mut *tx, Event::success(actor, ctx.id, action, target, detail)).await?;
    tx.commit().await?;
    if let Some(settled) = reconciled.settled {
        state.metrics.record_settled(&settled);
    }
    Ok(Json(json!({ "request_id": id, "state": b.to })))
}

#[cfg(test)]
mod tests {
    use super::is_valid_request_resource;

    #[test]
    fn accepts_resource_ids_mcp_upstream_ids_and_unknown() {
        for valid in ["chat-model", "mcp:upstream-1", "_unknown"] {
            assert!(is_valid_request_resource(valid), "{valid}");
        }
        for invalid in ["mcp:", "mcp:BAD", "mcp:a:b", "foo:bar", "_other", "_bad"] {
            assert!(!is_valid_request_resource(invalid), "{invalid}");
        }
    }
}
