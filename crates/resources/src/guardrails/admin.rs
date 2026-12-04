//! Operator guardrail policy management, dry-run evaluation, and lockout clearing routes.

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
use uuid::Uuid;

use super::{
    engine::{
        EvalStage, GuardrailAction, GuardrailRule, GuardrailStage, HitLimit, evaluate_text,
        validate_hit_limit, validate_rules,
    },
    runtime::load_policies,
};
use crate::{
    admin_resources::{AppListQuery, yes},
    state::State,
};

/// Finish a guardrail write commit in a tracked task so HTTP handler cancellation cannot commit
/// a policy change without invalidating the process-local cache.
pub(super) async fn commit_and_invalidate(
    state: &State,
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
) -> ApiResult<()> {
    // ponytail: single-replica exact invalidation on admin commits; add PostgreSQL LISTEN/NOTIFY invalidation in Phase 3 multi-replica HA
    let owner = state.clone();
    let handle = state.tracker.spawn(async move {
        struct InvalidateOnDrop(State);
        impl Drop for InvalidateOnDrop {
            fn drop(&mut self) {
                self.0.guardrail_cache.invalidate();
            }
        }
        let _guard = InvalidateOnDrop(owner);
        tx.commit().await
    });
    handle
        .await
        .map_err(|_| ApiError::new(Code::Unavailable))?
        .map_err(ApiError::from)
}

#[utoipa::path(get, path = "/api/v1/admin/guardrails", tag = "guardrails", responses((status = 200, description = "Guardrail policies", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<AppListQuery>,
) -> ApiResult<Json<Value>> {
    let (app_id, limit) = q.into_parts()?;
    let items: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'id', id, 'display_name', display_name, 'app_id', app_id, 'stage', stage,
                'action', action, 'priority', priority, 'enabled', enabled,
                'rules', rules, 'hit_limit', hit_limit,
                'created_at', created_at, 'updated_at', updated_at
            )
           FROM guardrail_policies
          WHERE ($1::text IS NULL OR app_id = $1)
          ORDER BY priority ASC, id ASC
          LIMIT $2",
    )
    .bind(app_id)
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
    stage: GuardrailStage,
    action: GuardrailAction,
    #[serde(default = "default_priority")]
    priority: i32,
    #[serde(default = "yes")]
    enabled: bool,
    rules: Vec<GuardrailRule>,
    #[serde(default)]
    hit_limit: Option<HitLimit>,
}

fn default_priority() -> i32 {
    100
}

fn check_priority(priority: i32) -> ApiResult<()> {
    if !(0..=10_000).contains(&priority) {
        return Err(ApiError::validation("priority must be between 0 and 10000").field("/priority"));
    }
    Ok(())
}

#[utoipa::path(post, path = "/api/v1/admin/guardrails", tag = "guardrails", request_body = serde_json::Value, responses((status = 201, description = "Created guardrail policy", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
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
    check_priority(b.priority)?;
    validate_rules(&b.rules)?;
    if let Some(limit) = &b.hit_limit {
        validate_hit_limit(limit)?;
    }
    if let Some(app_id) = &b.app_id {
        kernel::id::require_existing_app(&state.kernel.db, app_id).await?;
    }

    let rules_json = serde_json::to_value(&b.rules).map_err(ApiError::internal)?;
    let limit_json = b
        .hit_limit
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(ApiError::internal)?;
    let mut tx = state.kernel.db.begin().await?;
    let row: Option<Value> = sqlx::query_scalar(
        "INSERT INTO guardrail_policies
            (id, display_name, app_id, stage, action, priority, enabled, rules, hit_limit, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT (id) DO NOTHING
         RETURNING jsonb_build_object(
             'id', id, 'display_name', display_name, 'app_id', app_id, 'stage', stage,
             'action', action, 'priority', priority, 'enabled', enabled,
             'rules', rules, 'hit_limit', hit_limit,
             'created_at', created_at, 'updated_at', updated_at
         )",
    )
    .bind(&b.id)
    .bind(b.display_name.trim())
    .bind(&b.app_id)
    .bind(b.stage.as_str())
    .bind(b.action.as_str())
    .bind(b.priority)
    .bind(b.enabled)
    .bind(&rules_json)
    .bind(&limit_json)
    .bind(op.principal.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(created) = row else {
        return Err(id_taken("A guardrail policy", &b.id));
    };
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "guardrail.create",
            ("guardrail_policy", &b.id),
            json!({ "stage": b.stage.as_str(), "action": b.action.as_str(), "app_id": b.app_id }),
        ),
    )
    .await?;
    commit_and_invalidate(&state, tx).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateBody {
    display_name: Option<String>,
    stage: Option<GuardrailStage>,
    action: Option<GuardrailAction>,
    priority: Option<i32>,
    enabled: Option<bool>,
    rules: Option<Vec<GuardrailRule>>,
    #[serde(default, deserialize_with = "kernel::nullable")]
    hit_limit: Option<Option<HitLimit>>,
}

#[utoipa::path(patch, path = "/api/v1/admin/guardrails/{id}", tag = "guardrails", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "Updated guardrail policy", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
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
    if let Some(priority) = b.priority {
        check_priority(priority)?;
    }
    if let Some(rules) = &b.rules {
        validate_rules(rules)?;
    }
    if let Some(Some(limit)) = &b.hit_limit {
        validate_hit_limit(limit)?;
    }

    let rules_json = b
        .rules
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(ApiError::internal)?;
    let (set_limit, limit_json) = match &b.hit_limit {
        None => (false, None),
        Some(None) => (true, None),
        Some(Some(l)) => (true, Some(serde_json::to_value(l).map_err(ApiError::internal)?)),
    };

    let mut tx = state.kernel.db.begin().await?;
    let row: Option<Value> = sqlx::query_scalar(
        "UPDATE guardrail_policies
            SET display_name = COALESCE($2, display_name),
                stage = COALESCE($3, stage),
                action = COALESCE($4, action),
                priority = COALESCE($5, priority),
                enabled = COALESCE($6, enabled),
                rules = COALESCE($7, rules),
                hit_limit = CASE WHEN $8 THEN $9 ELSE hit_limit END,
                updated_at = now()
          WHERE id = $1
         RETURNING jsonb_build_object(
             'id', id, 'display_name', display_name, 'app_id', app_id, 'stage', stage,
             'action', action, 'priority', priority, 'enabled', enabled,
             'rules', rules, 'hit_limit', hit_limit,
             'created_at', created_at, 'updated_at', updated_at
         )",
    )
    .bind(&id)
    .bind(b.display_name.as_deref().map(str::trim))
    .bind(b.stage.map(GuardrailStage::as_str))
    .bind(b.action.map(GuardrailAction::as_str))
    .bind(b.priority)
    .bind(b.enabled)
    .bind(rules_json)
    .bind(set_limit)
    .bind(limit_json)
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
            "guardrail.update",
            ("guardrail_policy", &id),
            json!({ "enabled": updated["enabled"], "priority": updated["priority"] }),
        ),
    )
    .await?;
    commit_and_invalidate(&state, tx).await?;
    Ok(Json(updated))
}

#[utoipa::path(delete, path = "/api/v1/admin/guardrails/{id}", tag = "guardrails", params(("id" = String, Path)), responses((status = 200, description = "Deleted policy", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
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
    let done = sqlx::query("DELETE FROM guardrail_policies WHERE id = $1")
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
            "guardrail.delete",
            ("guardrail_policy", id.as_str()),
            json!({}),
        ),
    )
    .await?;
    commit_and_invalidate(&state, tx).await?;
    Ok(Json(json!({ "deleted": true, "id": id })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluateBody {
    #[serde(default)]
    app_id: Option<String>,
    stage: EvalStage,
    text: String,
}

#[utoipa::path(post, path = "/api/v1/admin/guardrails/evaluate", tag = "guardrails", request_body = serde_json::Value, responses((status = 200, description = "Dry-run guardrail evaluation result", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn evaluate(
    AxState(state): AxState<State>,
    _op: Operator,
    Body(b): Body<EvaluateBody>,
) -> ApiResult<Json<Value>> {
    if let Some(app_id) = &b.app_id
        && !is_valid_id(app_id)
    {
        return Err(invalid_id().field("/app_id"));
    }
    let max_chars = state.kernel.config.limits.model_max_input_chars;
    if b.text.chars().count() > max_chars {
        return Err(
            ApiError::validation(format!("text must be at most {max_chars} characters")).field("/text"),
        );
    }
    let policies = load_policies(&state.kernel.db, b.app_id.as_deref(), b.stage).await?;
    let outcome = evaluate_text(&policies, b.stage, &b.text);
    Ok(Json(serde_json::to_value(outcome).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
pub struct HitsQuery {
    app_id: Option<String>,
    policy_id: Option<String>,
    limit: Option<i64>,
}

#[utoipa::path(get, path = "/api/v1/admin/guardrails/hits", tag = "guardrails", responses((status = 200, description = "Recent guardrail hit metadata", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn hits(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<HitsQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(app_id) = q.app_id.as_deref()
        && !is_valid_id(app_id)
    {
        return Err(invalid_id());
    }
    if let Some(policy_id) = q.policy_id.as_deref()
        && !is_valid_id(policy_id)
    {
        return Err(invalid_id());
    }
    let limit = page_limit(q.limit);
    let items: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'id', h.id, 'policy_id', h.policy_id, 'request_id', h.request_id,
                'app_id', h.app_id, 'principal_id', h.principal_id, 'principal_subject', p.subject,
                'api_key_id', h.api_key_id, 'stage', h.stage, 'rule_kind', h.rule_kind,
                'action', h.action, 'match_count', h.match_count, 'created_at', h.created_at
            )
           FROM guardrail_hits h
           JOIN principals p ON p.id = h.principal_id
          WHERE ($1::text IS NULL OR h.app_id = $1)
            AND ($2::text IS NULL OR h.policy_id = $2)
          ORDER BY h.created_at DESC, h.id DESC
          LIMIT $3",
    )
    .bind(q.app_id)
    .bind(q.policy_id)
    .bind(limit)
    .fetch_all(&state.kernel.db)
    .await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
pub struct LocksQuery {
    active_only: Option<bool>,
    limit: Option<i64>,
}

#[utoipa::path(get, path = "/api/v1/admin/guardrails/locks", tag = "guardrails", responses((status = 200, description = "Guardrail lockouts", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn locks(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<LocksQuery>,
) -> ApiResult<Json<Value>> {
    let active_only = q.active_only.unwrap_or(true);
    let limit = page_limit(q.limit);
    let items: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'id', l.id, 'policy_id', l.policy_id, 'app_id', l.app_id,
                'principal_id', l.principal_id, 'principal_subject', p.subject,
                'reason', l.reason, 'locked_until', l.locked_until,
                'cleared_at', l.cleared_at, 'created_at', l.created_at
            )
           FROM guardrail_locks l
           JOIN principals p ON p.id = l.principal_id
          WHERE (NOT $1 OR (l.cleared_at IS NULL AND l.locked_until > now()))
          ORDER BY l.created_at DESC, l.id DESC
          LIMIT $2",
    )
    .bind(active_only)
    .bind(limit)
    .fetch_all(&state.kernel.db)
    .await?;
    Ok(Json(json!({ "items": items })))
}

#[utoipa::path(delete, path = "/api/v1/admin/guardrails/locks/{id}", tag = "guardrails", params(("id" = String, Path)), responses((status = 200, description = "Cleared guardrail lock", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn clear_lock(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<Uuid>,
) -> ApiResult<Json<Value>> {
    let mut tx = state.kernel.db.begin().await?;
    let row: Option<Value> = sqlx::query_scalar(
        "UPDATE guardrail_locks
            SET cleared_at = COALESCE(cleared_at, now()),
                cleared_by = COALESCE(cleared_by, $2)
          WHERE id = $1
         RETURNING jsonb_build_object(
             'id', id, 'policy_id', policy_id, 'app_id', app_id,
             'principal_id', principal_id, 'reason', reason,
             'locked_until', locked_until, 'cleared_at', cleared_at, 'created_at', created_at
         )",
    )
    .bind(id)
    .bind(op.principal.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(cleared) = row else {
        return Err(ApiError::new(Code::NotFound));
    };
    let target_id = id.to_string();
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "guardrail.lock_clear",
            ("guardrail_lock", &target_id),
            json!({ "policy_id": cleared["policy_id"], "principal_id": cleared["principal_id"] }),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(cleared))
}
