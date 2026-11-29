//! Operator routes for managing model routing aliases (`/api/v1/admin/routes*`).

use std::collections::HashSet;

use axum::{Json, extract::State as AxState, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, Params, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    id::{check_display_name, id_taken, invalid_id, is_valid_id},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{RouteStrategy, RouteTarget, begin_shared_id_creation, validate_targets};
use crate::{admin_resources::yes, state::State};

#[derive(Deserialize)]
pub struct ListQuery {
    app_id: Option<String>,
    limit: Option<i64>,
}

async fn check_model_targets(db: &PgPool, targets: &[RouteTarget]) -> ApiResult<()> {
    validate_targets(targets)?;
    let ids: Vec<&str> = targets.iter().map(|t| t.resource_id.as_str()).collect();
    let found: Vec<String> =
        sqlx::query_scalar("SELECT id FROM resources WHERE id = ANY($1) AND kind = 'model'")
            .bind(&ids)
            .fetch_all(db)
            .await?;
    let present: HashSet<&str> = found.iter().map(String::as_str).collect();
    for (i, t) in targets.iter().enumerate() {
        if !present.contains(t.resource_id.as_str()) {
            return Err(ApiError::validation(format!(
                "Target '{}' must be an existing model resource.",
                t.resource_id
            ))
            .field(format!("/targets/{i}/resource_id")));
        }
    }
    Ok(())
}

#[utoipa::path(get, path = "/api/v1/admin/routes", tag = "routing", responses((status = 200, description = "Model routing aliases", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(app_id) = q.app_id.as_deref()
        && !is_valid_id(app_id)
    {
        return Err(invalid_id());
    }
    let limit = page_limit(q.limit);
    let items: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'id', id, 'display_name', display_name, 'app_id', app_id,
                'strategy', strategy, 'targets', targets, 'enabled', enabled,
                'created_at', created_at, 'updated_at', updated_at
            )
           FROM model_routes
          WHERE ($1::text IS NULL OR app_id = $1)
          ORDER BY id ASC
          LIMIT $2",
    )
    .bind(q.app_id)
    .bind(limit)
    .fetch_all(&state.kernel.db)
    .await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    id: String,
    display_name: String,
    #[serde(default)]
    app_id: Option<String>,
    strategy: RouteStrategy,
    targets: Vec<RouteTarget>,
    #[serde(default = "yes")]
    enabled: bool,
}

#[utoipa::path(post, path = "/api/v1/admin/routes", tag = "routing", request_body = serde_json::Value, responses((status = 201, description = "Created model route", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn create(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    Body(b): Body<CreateBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if !is_valid_id(&b.id) {
        return Err(invalid_id());
    }
    check_display_name(&b.display_name)?;
    check_model_targets(&state.kernel.db, &b.targets).await?;
    if let Some(app_id) = &b.app_id {
        kernel::id::require_existing_app(&state.kernel.db, app_id).await?;
    }

    let targets_json = serde_json::to_value(&b.targets).map_err(ApiError::internal)?;
    let mut tx = begin_shared_id_creation(&state.kernel.db, &b.id).await?;
    let resource_exists =
        sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM resources WHERE id = $1)")
            .bind(&b.id)
            .fetch_one(&mut *tx)
            .await?;
    if resource_exists {
        tx.rollback().await?;
        return Err(crate::admin_resources::refused(
            &state.kernel.db,
            op.principal.id,
            "route.create",
            ("model_route", &b.id),
            &ctx,
            id_taken("A resource", &b.id),
        )
        .await);
    }
    let row: Option<Value> = sqlx::query_scalar(
        "INSERT INTO model_routes (id, display_name, app_id, strategy, targets, enabled, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (id) DO NOTHING
         RETURNING jsonb_build_object(
             'id', id, 'display_name', display_name, 'app_id', app_id,
             'strategy', strategy, 'targets', targets, 'enabled', enabled,
             'created_at', created_at, 'updated_at', updated_at
         )",
    )
    .bind(&b.id)
    .bind(b.display_name.trim())
    .bind(&b.app_id)
    .bind(b.strategy.as_str())
    .bind(&targets_json)
    .bind(b.enabled)
    .bind(op.principal.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(created) = row else {
        return Err(id_taken("A model route", &b.id));
    };
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "route.create",
            ("model_route", &b.id),
            json!({ "strategy": b.strategy.as_str(), "app_id": b.app_id }),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(created)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateBody {
    display_name: Option<String>,
    strategy: Option<RouteStrategy>,
    targets: Option<Vec<RouteTarget>>,
    enabled: Option<bool>,
}

#[utoipa::path(patch, path = "/api/v1/admin/routes/{id}", tag = "routing", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "Updated model route", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn update(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<UpdateBody>,
) -> ApiResult<Json<Value>> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    if let Some(name) = &b.display_name {
        check_display_name(name)?;
    }
    if let Some(targets) = &b.targets {
        check_model_targets(&state.kernel.db, targets).await?;
    }
    let targets_json = b
        .targets
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(ApiError::internal)?;

    let mut tx = state.kernel.db.begin().await?;
    let row: Option<Value> = sqlx::query_scalar(
        "UPDATE model_routes
            SET display_name = COALESCE($2, display_name),
                strategy = COALESCE($3, strategy),
                targets = COALESCE($4, targets),
                enabled = COALESCE($5, enabled),
                updated_at = now()
          WHERE id = $1
         RETURNING jsonb_build_object(
             'id', id, 'display_name', display_name, 'app_id', app_id,
             'strategy', strategy, 'targets', targets, 'enabled', enabled,
             'created_at', created_at, 'updated_at', updated_at
         )",
    )
    .bind(&id)
    .bind(b.display_name.as_deref().map(str::trim))
    .bind(b.strategy.map(RouteStrategy::as_str))
    .bind(targets_json)
    .bind(b.enabled)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(updated) = row else {
        return Err(ApiError::new(Code::NotFound));
    };
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "route.update",
            ("model_route", &id),
            json!({ "enabled": updated["enabled"] }),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(updated))
}

#[utoipa::path(delete, path = "/api/v1/admin/routes/{id}", tag = "routing", params(("id" = String, Path)), responses((status = 200, description = "Deleted model route", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn remove(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    let mut tx = state.kernel.db.begin().await?;
    let done = sqlx::query("DELETE FROM model_routes WHERE id = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    if done.rows_affected() == 0 {
        return Err(ApiError::new(Code::NotFound));
    }
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "route.delete",
            ("model_route", &id),
            json!({}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "deleted": true, "id": id })))
}
