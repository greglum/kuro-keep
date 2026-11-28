//! Operator CRUD, immutable revisions, and dry-run render preview routes for `/api/v1/admin/prompts*`.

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

use super::{
    runtime::{RenderBody, RenderedPrompt, load_and_render},
    template::{PromptVariable, resolve_variables},
};
use crate::{admin_resources::yes, state::State};

const MAX_DESC_CHARS: usize = 500;
const MAX_TAGS: usize = 20;
const MAX_TAG_CHARS: usize = 32;

#[derive(Deserialize)]
pub struct ListQuery {
    app_id: Option<String>,
    limit: Option<i64>,
}

fn check_description(desc: &str) -> ApiResult<String> {
    let t = desc.trim();
    if t.chars().count() > MAX_DESC_CHARS || t.chars().any(char::is_control) {
        return Err(ApiError::validation(format!(
            "description must be at most {MAX_DESC_CHARS} non-control chars"
        ))
        .field("/description"));
    }
    Ok(t.to_owned())
}

fn check_tags(tags: &[String]) -> ApiResult<Vec<String>> {
    if tags.len() > MAX_TAGS {
        return Err(ApiError::validation(format!("At most {MAX_TAGS} tags allowed.")).field("/tags"));
    }
    let mut out = Vec::new();
    for (i, raw) in tags.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.chars().count() > MAX_TAG_CHARS || t.chars().any(char::is_control) {
            return Err(
                ApiError::validation("Each tag must be 1 to 32 non-control characters.")
                    .field(format!("/tags/{i}")),
            );
        }
        if !out.iter().any(|x| x == t) {
            out.push(t.to_owned());
        }
    }
    Ok(out)
}

fn check_revision_fields(
    state: &State,
    system: &str,
    user: &str,
    variables: Option<Vec<PromptVariable>>,
    default_model: Option<&str>,
    default_max_tokens: Option<i32>,
) -> ApiResult<(Vec<PromptVariable>, Option<String>)> {
    let max_chars = state.kernel.config.limits.model_max_input_chars;
    if system.chars().count() > max_chars {
        return Err(
            ApiError::validation(format!("system_template exceeds {max_chars} chars."))
                .field("/system_template"),
        );
    }
    if user.chars().count() > max_chars {
        return Err(
            ApiError::validation(format!("user_template exceeds {max_chars} chars.")).field("/user_template"),
        );
    }
    if system.trim().is_empty() && user.trim().is_empty() {
        return Err(ApiError::validation(
            "At least one of system_template or user_template must be non-empty.",
        )
        .field("/user_template"));
    }
    let model = match default_model {
        Some(m) if !m.trim().is_empty() => {
            let trimmed = m.trim();
            if !is_valid_id(trimmed) {
                return Err(invalid_id().field("/default_model"));
            }
            Some(trimmed.to_owned())
        }
        _ => None,
    };
    if let Some(toks) = default_max_tokens {
        let cap = i32::try_from(state.kernel.config.limits.model_max_output_tokens).unwrap_or(i32::MAX);
        if !(1..=cap).contains(&toks) {
            return Err(
                ApiError::validation(format!("default_max_tokens must be between 1 and {cap}."))
                    .field("/default_max_tokens"),
            );
        }
    }
    let resolved = resolve_variables(system, user, variables)?;
    Ok((resolved, model))
}

#[utoipa::path(get, path = "/api/v1/admin/prompts", tag = "prompts", responses((status = 200, description = "Paged prompts", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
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
                'id', p.id, 'display_name', p.display_name, 'description', p.description,
                'app_id', p.app_id, 'tags', p.tags, 'current_version', p.current_version,
                'enabled', p.enabled, 'default_model', r.default_model,
                'default_max_tokens', r.default_max_tokens, 'variables', r.variables,
                'created_at', p.created_at, 'updated_at', p.updated_at
            )
           FROM prompts p
           JOIN prompt_revisions r ON r.prompt_id = p.id AND r.version = p.current_version
          WHERE ($1::text IS NULL OR p.app_id = $1)
          ORDER BY p.id ASC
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
    description: String,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default)]
    system_template: String,
    #[serde(default)]
    user_template: String,
    #[serde(default)]
    variables: Option<Vec<PromptVariable>>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    default_max_tokens: Option<i32>,
}

#[utoipa::path(post, path = "/api/v1/admin/prompts", tag = "prompts", request_body = serde_json::Value, responses((status = 201, description = "Created prompt v1", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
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
    let desc = check_description(&b.description)?;
    let tags = check_tags(&b.tags)?;
    let (vars, model) = check_revision_fields(
        &state,
        &b.system_template,
        &b.user_template,
        b.variables,
        b.default_model.as_deref(),
        b.default_max_tokens,
    )?;
    if let Some(app_id) = &b.app_id {
        if !is_valid_id(app_id) {
            return Err(invalid_id().field("/app_id"));
        }
        let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM apps WHERE id = $1)")
            .bind(app_id)
            .fetch_one(&state.kernel.db)
            .await?;
        if !exists {
            return Err(ApiError::new(Code::NotFound)
                .field("/app_id")
                .fix("Choose an existing app_id."));
        }
    }

    let vars_json = serde_json::to_value(&vars).map_err(ApiError::internal)?;
    let mut tx = state.kernel.db.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO prompts (id, display_name, description, app_id, tags, current_version, enabled, created_by)
         VALUES ($1, $2, $3, $4, $5, 1, $6, $7)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(&b.id)
    .bind(b.display_name.trim())
    .bind(&desc)
    .bind(&b.app_id)
    .bind(&tags)
    .bind(b.enabled)
    .bind(op.principal.id)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(id_taken("A prompt", &b.id));
    }
    sqlx::query(
        "INSERT INTO prompt_revisions
            (prompt_id, version, system_template, user_template, variables, default_model, default_max_tokens, created_by)
         VALUES ($1, 1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(&b.id)
    .bind(&b.system_template)
    .bind(&b.user_template)
    .bind(&vars_json)
    .bind(&model)
    .bind(b.default_max_tokens)
    .bind(op.principal.id)
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "prompt.create",
            ("prompt", &b.id),
            json!({ "version": 1, "app_id": b.app_id }),
        ),
    )
    .await?;
    tx.commit().await?;
    let detail = fetch_detail(&state, &b.id).await?;
    Ok((StatusCode::CREATED, Json(detail)))
}

async fn fetch_detail(state: &State, id: &str) -> ApiResult<Value> {
    let meta: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'id', id, 'display_name', display_name, 'description', description,
                'app_id', app_id, 'tags', tags, 'current_version', current_version,
                'enabled', enabled, 'created_at', created_at, 'updated_at', updated_at
            )
           FROM prompts WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.kernel.db)
    .await?;
    let Some(mut meta) = meta else {
        return Err(ApiError::new(Code::NotFound));
    };
    let revisions: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'version', version, 'system_template', system_template,
                'user_template', user_template, 'variables', variables,
                'default_model', default_model, 'default_max_tokens', default_max_tokens,
                'created_at', created_at
            )
           FROM prompt_revisions
          WHERE prompt_id = $1
          ORDER BY version DESC",
    )
    .bind(id)
    .fetch_all(&state.kernel.db)
    .await?;
    if let Some(obj) = meta.as_object_mut() {
        obj.insert("revisions".into(), Value::Array(revisions));
    }
    Ok(meta)
}

#[utoipa::path(get, path = "/api/v1/admin/prompts/{id}", tag = "prompts", params(("id" = String, Path)), responses((status = 200, description = "Prompt and revision history", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn get(
    AxState(state): AxState<State>,
    _op: Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    Ok(Json(fetch_detail(&state, &id).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviseBody {
    #[serde(default)]
    system_template: String,
    #[serde(default)]
    user_template: String,
    #[serde(default)]
    variables: Option<Vec<PromptVariable>>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    default_max_tokens: Option<i32>,
}

#[utoipa::path(put, path = "/api/v1/admin/prompts/{id}", tag = "prompts", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "Prompt updated with new immutable revision", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn revise(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<ReviseBody>,
) -> ApiResult<Json<Value>> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    let (vars, model) = check_revision_fields(
        &state,
        &b.system_template,
        &b.user_template,
        b.variables,
        b.default_model.as_deref(),
        b.default_max_tokens,
    )?;
    let vars_json = serde_json::to_value(&vars).map_err(ApiError::internal)?;
    let mut tx = state.kernel.db.begin().await?;
    let next_ver: Option<i32> = sqlx::query_scalar(
        "UPDATE prompts
            SET current_version = current_version + 1, updated_at = now()
          WHERE id = $1
         RETURNING current_version",
    )
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(version) = next_ver else {
        return Err(ApiError::new(Code::NotFound));
    };
    sqlx::query(
        "INSERT INTO prompt_revisions
            (prompt_id, version, system_template, user_template, variables, default_model, default_max_tokens, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(&id)
    .bind(version)
    .bind(&b.system_template)
    .bind(&b.user_template)
    .bind(&vars_json)
    .bind(&model)
    .bind(b.default_max_tokens)
    .bind(op.principal.id)
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "prompt.revise",
            ("prompt", &id),
            json!({ "version": version }),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(fetch_detail(&state, &id).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchBody {
    display_name: Option<String>,
    description: Option<String>,
    tags: Option<Vec<String>>,
    enabled: Option<bool>,
}

#[utoipa::path(patch, path = "/api/v1/admin/prompts/{id}", tag = "prompts", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "Updated prompt metadata", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn update(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<PatchBody>,
) -> ApiResult<Json<Value>> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    if let Some(name) = &b.display_name {
        check_display_name(name)?;
    }
    let desc = b.description.as_deref().map(check_description).transpose()?;
    let tags = b.tags.as_deref().map(check_tags).transpose()?;

    let mut tx = state.kernel.db.begin().await?;
    let updated: Option<Value> = sqlx::query_scalar(
        "UPDATE prompts
            SET display_name = COALESCE($2, display_name),
                description = COALESCE($3, description),
                tags = COALESCE($4, tags),
                enabled = COALESCE($5, enabled),
                updated_at = now()
          WHERE id = $1
         RETURNING jsonb_build_object(
             'id', id, 'display_name', display_name, 'description', description,
             'app_id', app_id, 'tags', tags, 'current_version', current_version,
             'enabled', enabled, 'created_at', created_at, 'updated_at', updated_at
         )",
    )
    .bind(&id)
    .bind(b.display_name.as_deref().map(str::trim))
    .bind(desc)
    .bind(tags)
    .bind(b.enabled)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = updated else {
        return Err(ApiError::new(Code::NotFound));
    };
    audit::record(
        &mut *tx,
        Event::success(
            op.principal.id,
            ctx.id,
            "prompt.update",
            ("prompt", &id),
            json!({ "enabled": row["enabled"] }),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(row))
}

#[utoipa::path(delete, path = "/api/v1/admin/prompts/{id}", tag = "prompts", params(("id" = String, Path)), responses((status = 200, description = "Deleted prompt", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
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
    let done = sqlx::query("DELETE FROM prompts WHERE id = $1")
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
            "prompt.delete",
            ("prompt", &id),
            json!({}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "deleted": true, "id": id })))
}

#[utoipa::path(post, path = "/api/v1/admin/prompts/{id}/render", tag = "prompts", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "Rendered prompt preview", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn render(
    AxState(state): AxState<State>,
    _op: Operator,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<RenderBody>,
) -> ApiResult<Json<RenderedPrompt>> {
    let max_chars = state.kernel.config.limits.model_max_input_chars;
    let rendered = load_and_render(&state.kernel.db, None, &id, b.version, &b.variables, max_chars).await?;
    Ok(Json(rendered))
}
