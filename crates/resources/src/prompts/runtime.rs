//! Prompt loading, variable rendering, and app-facing runtime prompt endpoints (`/_mw/api/v1/prompts*`).

use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Body, Code, PathArgs,
    context::AppSession,
    id::{invalid_id, is_valid_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, types::Json as SqlJson};

use super::template::{PromptVariable, render_template};
use crate::state::State;

/// Enabled prompt summary shared by app runtime and MCP prompt listing.
#[derive(sqlx::FromRow, Serialize)]
pub(crate) struct EnabledPromptRow {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub app_id: Option<String>,
    pub tags: Vec<String>,
    pub current_version: i32,
    pub variables: SqlJson<Vec<PromptVariable>>,
    pub default_model: Option<String>,
    pub default_max_tokens: Option<i32>,
}

/// List enabled prompts visible to `app_id`. Pass `limit: None` for full discovery (MCP) or
/// `Some(n)` for bounded REST listings.
pub(crate) async fn list_enabled_prompts(
    db: &PgPool,
    app_id: &str,
    limit: Option<i64>,
) -> ApiResult<Vec<EnabledPromptRow>> {
    let rows = sqlx::query_as(
        "SELECT p.id, p.display_name, p.description, p.app_id, p.tags, p.current_version,
                r.variables, r.default_model, r.default_max_tokens
           FROM prompts p
           JOIN prompt_revisions r ON r.prompt_id = p.id AND r.version = p.current_version
          WHERE p.enabled AND (p.app_id IS NULL OR p.app_id = $1)
          ORDER BY p.id ASC
          LIMIT $2",
    )
    .bind(app_id)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

#[derive(Debug, Clone, Serialize)]
pub struct RenderedPrompt {
    pub prompt_id: String,
    pub version: i32,
    pub system: Option<String>,
    pub user: Option<String>,
    pub default_model: Option<String>,
    pub default_max_tokens: Option<u32>,
}

#[derive(sqlx::FromRow)]
struct PromptRevRow {
    version: i32,
    system_template: String,
    user_template: String,
    variables: SqlJson<Vec<PromptVariable>>,
    default_model: Option<String>,
    default_max_tokens: Option<i32>,
}

pub(crate) async fn load_and_render(
    db: &PgPool,
    app_id: Option<&str>,
    prompt_id: &str,
    version: Option<i32>,
    values: &Map<String, Value>,
    max_chars: usize,
) -> ApiResult<RenderedPrompt> {
    if !is_valid_id(prompt_id) {
        return Err(invalid_id().field("/prompt_id"));
    }
    if let Some(v) = version
        && v < 1
    {
        return Err(ApiError::validation("prompt_version must be >= 1").field("/prompt_version"));
    }
    let row: Option<PromptRevRow> = sqlx::query_as(
        "SELECT r.version, r.system_template, r.user_template, r.variables,
                r.default_model, r.default_max_tokens
           FROM prompts p
           JOIN prompt_revisions r ON r.prompt_id = p.id
          WHERE p.id = $1
            AND p.enabled
            AND ($2::text IS NULL OR p.app_id IS NULL OR p.app_id = $2)
            AND r.version = COALESCE($3, p.current_version)",
    )
    .bind(prompt_id)
    .bind(app_id)
    .bind(version)
    .fetch_optional(db)
    .await?;

    let Some(row) = row else {
        return Err(
            ApiError::new(Code::NotFound).fix("Choose an enabled prompt ID and valid version for this app.")
        );
    };
    let sys_raw = render_template(&row.system_template, &row.variables.0, values, max_chars)?;
    let usr_raw = render_template(&row.user_template, &row.variables.0, values, max_chars)?;
    let total_chars = sys_raw.chars().count() + usr_raw.chars().count();
    if total_chars > max_chars {
        return Err(ApiError::validation(format!(
            "Rendered prompt exceeds {max_chars} characters."
        )));
    }
    Ok(RenderedPrompt {
        prompt_id: prompt_id.to_owned(),
        version: row.version,
        system: (!sys_raw.trim().is_empty()).then_some(sys_raw),
        user: (!usr_raw.trim().is_empty()).then_some(usr_raw),
        default_model: row.default_model,
        default_max_tokens: row.default_max_tokens.and_then(|v| u32::try_from(v).ok()),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenderBody {
    #[serde(default)]
    pub version: Option<i32>,
    #[serde(default)]
    pub variables: Map<String, Value>,
}

#[utoipa::path(get, path = "/_mw/api/v1/prompts", tag = "prompts", responses((status = 200, description = "Enabled prompts accessible to the current app", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn list_app(AxState(state): AxState<State>, app: AppSession) -> ApiResult<Json<Value>> {
    let mut conn = state.kernel.db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, app.session.principal.id, &app.app_id).await? {
        return Err(ApiError::new(Code::Forbidden));
    }
    drop(conn);
    let items = list_enabled_prompts(&state.kernel.db, &app.app_id, Some(200)).await?;
    Ok(Json(json!({ "items": items })))
}

#[utoipa::path(post, path = "/_mw/api/v1/prompts/{id}/render", tag = "prompts", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "Rendered prompt templates", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn render_app(
    AxState(state): AxState<State>,
    app: AppSession,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<RenderBody>,
) -> ApiResult<Json<RenderedPrompt>> {
    let mut conn = state.kernel.db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, app.session.principal.id, &app.app_id).await? {
        return Err(ApiError::new(Code::Forbidden));
    }
    drop(conn);
    let max_chars = state.kernel.config.limits.model_max_input_chars;
    let rendered = load_and_render(
        &state.kernel.db,
        Some(&app.app_id),
        &id,
        b.version,
        &b.variables,
        max_chars,
    )
    .await?;
    Ok(Json(rendered))
}
