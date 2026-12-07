//! Operator per-principal monthly allowance overrides (`/api/v1/admin/budgets/{app}/principals*`).

use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Body, Code, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    accounting::{held_states, period_of},
    state::State,
};

#[utoipa::path(
    get,
    path = "/api/v1/admin/budgets/{app}/principals",
    tag = "ledger",
    params(("app" = String, Path)),
    responses(
        (status = 200, description = "Per-principal monthly allowances and current period usage", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub async fn list(
    AxState(state): AxState<State>,
    _op: Operator,
    PathArgs(app): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    kernel::id::require_existing_app(&state.kernel.db, &app).await?;
    let period = period_of(time::OffsetDateTime::now_utc());
    let items: Vec<Value> = sqlx::query_scalar(concat!(
        "SELECT jsonb_build_object(
                  'app_id', pb.app_id,
                  'principal_id', pb.principal_id,
                  'principal_subject', p.subject,
                  'principal_display_name', p.display_name,
                  'token_limit', pb.token_limit,
                  'cost_limit_micros', pb.cost_limit_micros,
                  'period', $2::date,
                  'settled_tokens', COALESCE(u.settled_tokens, 0),
                  'settled_cost_micros', COALESCE(u.settled_cost_micros, 0),
                  'open_tokens', COALESCE(u.open_tokens, 0),
                  'unresolved_tokens', COALESCE(u.unresolved_tokens, 0),
                  'updated_at', pb.updated_at
                )
           FROM principal_budgets pb
           JOIN principals p ON p.id = pb.principal_id
           LEFT JOIN LATERAL (
                SELECT SUM(COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0))
                           FILTER (WHERE state = 'settled' AND period = $2)::bigint AS settled_tokens,
                       SUM(COALESCE(cost_micros, 0))
                           FILTER (WHERE state = 'settled' AND period = $2)::bigint AS settled_cost_micros,
                       SUM(est_tokens)
                           FILTER (WHERE state IN ('reserved', 'dispatched'))::bigint AS open_tokens,
                       SUM(est_tokens)
                           FILTER (WHERE state = 'unresolved')::bigint AS unresolved_tokens
                  FROM paid_operations
                 WHERE app_id = pb.app_id
                   AND principal_id = pb.principal_id
                   AND ((state = 'settled' AND period = $2)
                        OR ",
        held_states!(),
        ")
           ) u ON true
          WHERE pb.app_id = $1
          ORDER BY p.subject ASC, pb.principal_id ASC
          LIMIT 200",
    ))
    .bind(&app)
    .bind(period)
    .fetch_all(&state.kernel.db)
    .await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrincipalBudgetBody {
    token_limit: i64,
    cost_limit_micros: Option<i64>,
}

#[utoipa::path(
    put,
    path = "/api/v1/admin/budgets/{app}/principals/{principal_id}",
    tag = "ledger",
    params(("app" = String, Path), ("principal_id" = String, Path)),
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "Saved per-principal monthly allowance", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub async fn put(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs((app, principal_id)): PathArgs<(String, Uuid)>,
    Body(b): Body<PrincipalBudgetBody>,
) -> ApiResult<Json<Value>> {
    if b.token_limit < 0 || b.cost_limit_micros.is_some_and(|c| c < 0) {
        return Err(ApiError::validation(
            "token_limit and cost_limit_micros must not be negative",
        ));
    }
    let mut tx = state.kernel.db.begin().await?;
    kernel::id::require_existing_app(&mut *tx, &app).await?;
    let principal_exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM principals WHERE id = $1)")
        .bind(principal_id)
        .fetch_one(&mut *tx)
        .await?;
    if !principal_exists {
        return Err(ApiError::new(Code::NotFound).fix("Choose an existing principal_id."));
    }
    sqlx::query(
        "INSERT INTO principal_budgets (app_id, principal_id, token_limit, cost_limit_micros, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5, now())
         ON CONFLICT (app_id, principal_id) DO UPDATE
            SET token_limit = $3, cost_limit_micros = $4, updated_by = $5, updated_at = now()",
    )
    .bind(&app)
    .bind(principal_id)
    .bind(b.token_limit)
    .bind(b.cost_limit_micros)
    .bind(op.principal.id)
    .execute(&mut *tx)
    .await?;
    let detail = json!({
        "app_id": app,
        "principal_id": principal_id,
        "token_limit": b.token_limit,
        "cost_limit_micros": b.cost_limit_micros,
    });
    let target = format!("{app}:{principal_id}");
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "principal_budget.update",
            ("principal_budget", &target),
            detail.clone(),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(detail))
}

#[utoipa::path(
    delete,
    path = "/api/v1/admin/budgets/{app}/principals/{principal_id}",
    tag = "ledger",
    params(("app" = String, Path), ("principal_id" = String, Path)),
    responses(
        (status = 200, description = "Removed per-principal monthly allowance", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub async fn remove(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs((app, principal_id)): PathArgs<(String, Uuid)>,
) -> ApiResult<Json<Value>> {
    let mut tx = state.kernel.db.begin().await?;
    let deleted = sqlx::query("DELETE FROM principal_budgets WHERE app_id = $1 AND principal_id = $2")
        .bind(&app)
        .bind(principal_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if deleted == 0 {
        return Err(ApiError::new(Code::NotFound));
    }
    let target = format!("{app}:{principal_id}");
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "principal_budget.delete",
            ("principal_budget", &target),
            json!({ "app_id": app, "principal_id": principal_id }),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(
        json!({ "deleted": true, "app_id": app, "principal_id": principal_id }),
    ))
}
