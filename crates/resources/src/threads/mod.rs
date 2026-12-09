//! Opt-in persistent multi-turn conversation threads under `/_mw/api/v1/threads`.
//!
//! Privacy-by-default: apps must explicitly opt in via `apps.store_threads = true`.
//! Every thread is strictly owned by `(app_id, principal_id)` from the authenticated
//! `AppSession`, and every persisted title, system prompt, user turn, and assistant reply
//! passes through both active guardrails and a mandatory PII/secret storage redactor.

pub(crate) mod guard;
mod owner;
mod store;
pub(crate) mod turn;

pub use turn::turn;

use axum::{Json, body::Bytes, extract::State as AxState, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Code, Params, PathArgs,
    context::{AppSession, RequestCtx},
    id::{DISPLAY_NAME_RULE, ID_RULE, is_valid_display_name, is_valid_id},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use self::guard::{redact_for_storage, require_threads_enabled, require_threads_enabled_in};
use crate::{
    guardrails::prepared::GuardCaller,
    model::{Message, Role},
    state::State,
};

/// Maximum threads one principal may keep open in one app.
pub(crate) const MAX_THREADS_PER_USER_APP: i64 = 100;
/// Maximum persisted messages (user + assistant combined) in one thread.
pub(crate) const MAX_THREAD_MESSAGES: i64 = 200;
/// Maximum character length of a thread's saved system instruction.
pub(crate) const MAX_SYSTEM_PROMPT_CHARS: usize = 16_000;

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    limit: Option<i64>,
    cursor: Option<Uuid>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateThreadBody {
    pub title: String,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateThreadBody {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "kernel::nullable")]
    pub default_model: Option<Option<String>>,
}

fn validate_title(title: &str) -> ApiResult<String> {
    if !is_valid_display_name(title) {
        return Err(ApiError::validation(DISPLAY_NAME_RULE).field("/title"));
    }
    Ok(title.trim().to_owned())
}

fn validate_default_model(model: Option<&str>) -> ApiResult<Option<String>> {
    match model {
        None => Ok(None),
        Some(m) if m.trim().is_empty() => Ok(None),
        Some(m) if is_valid_id(m) => Ok(Some(m.to_owned())),
        Some(_) => Err(ApiError::validation(ID_RULE).field("/default_model")),
    }
}

fn validate_system_prompt(sys: Option<String>, max_chars: usize) -> ApiResult<Option<String>> {
    let Some(s) = sys else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let cap = max_chars.min(MAX_SYSTEM_PROMPT_CHARS);
    if trimmed.chars().count() > cap {
        return Err(ApiError::validation("system_prompt is too long")
            .field("/system_prompt")
            .fix(format!("Keep system_prompt within {cap} characters.")));
    }
    Ok(Some(trimmed.to_owned()))
}

#[utoipa::path(get, path = "/_mw/api/v1/threads", tag = "threads", responses((status = 200, description = "Paged conversation threads owned by the caller in this app", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    AxState(state): AxState<State>,
    app: AppSession,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    require_threads_enabled(&state, &app.app_id, app.session.principal.id).await?;
    let limit = page_limit(q.limit);
    let cursor_ts: Option<OffsetDateTime> = if let Some(cid) = q.cursor {
        sqlx::query_scalar(
            "SELECT updated_at FROM threads WHERE id = $1 AND app_id = $2 AND principal_id = $3",
        )
        .bind(cid)
        .bind(&app.app_id)
        .bind(app.session.principal.id)
        .fetch_optional(&state.kernel.db)
        .await?
    } else {
        None
    };
    if q.cursor.is_some() && cursor_ts.is_none() {
        return Ok(Json(json!({ "items": [], "next_cursor": null })));
    }
    let items: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                  'id', t.id,
                  'title', t.title,
                  'default_model', t.default_model,
                  'has_system_prompt', (t.system_prompt IS NOT NULL),
                  'message_count', (SELECT count(*) FROM thread_messages m WHERE m.thread_id = t.id),
                  'active_turn', (t.active_turn_id IS NOT NULL AND t.active_turn_expires_at > now()),
                  'created_at', t.created_at,
                  'updated_at', t.updated_at
                )
           FROM threads t
          WHERE t.app_id = $1
            AND t.principal_id = $2
            AND ($3::timestamptz IS NULL OR (t.updated_at, t.id) < ($3, $4))
          ORDER BY t.updated_at DESC, t.id DESC
          LIMIT $5",
    )
    .bind(&app.app_id)
    .bind(app.session.principal.id)
    .bind(cursor_ts)
    .bind(q.cursor)
    .bind(limit)
    .fetch_all(&state.kernel.db)
    .await?;
    let next = (items.len() as i64 == limit)
        .then(|| items.last().and_then(|v| v["id"].as_str().map(str::to_owned)))
        .flatten();
    Ok(Json(json!({ "items": items, "next_cursor": next })))
}

#[utoipa::path(post, path = "/_mw/api/v1/threads", tag = "threads", request_body = CreateThreadBody, responses((status = 201, description = "Created conversation thread", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn create(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let parsed: CreateThreadBody = crate::body::parse_plain(&body, "thread")?;
    let title = validate_title(&parsed.title)?;
    let default_model = validate_default_model(parsed.default_model.as_deref())?;
    let max_chars = state.kernel.config.limits.model_max_input_chars;
    let mut system_prompt = validate_system_prompt(parsed.system_prompt, max_chars)?;

    require_threads_enabled(&state, &app.app_id, app.session.principal.id).await?;

    let mut title_msg = vec![Message::text(Role::User, title)];
    crate::guardrails::runtime::evaluate_input(
        &state,
        GuardCaller {
            request_id: ctx.id,
            app_id: &app.app_id,
            principal_id: app.session.principal.id,
            api_key_id: None,
        },
        &mut system_prompt,
        &mut title_msg,
        &mut [],
    )
    .await?;
    let safe_title = validate_title(&redact_for_storage(&title_msg[0].content)?)?;
    let safe_system = match system_prompt {
        Some(s) => validate_system_prompt(Some(redact_for_storage(&s)?), max_chars)?,
        None => None,
    };

    let mut tx = state.kernel.db.begin().await?;
    let _gen = require_threads_enabled_in(&mut tx, &app.app_id, app.session.principal.id).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))")
        .bind(&app.app_id)
        .bind(app.session.principal.id.to_string())
        .execute(&mut *tx)
        .await?;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM threads WHERE app_id = $1 AND principal_id = $2")
            .bind(&app.app_id)
            .bind(app.session.principal.id)
            .fetch_one(&mut *tx)
            .await?;
    if count >= MAX_THREADS_PER_USER_APP {
        return Err(ApiError::with_message(
            Code::Conflict,
            format!("thread limit reached ({MAX_THREADS_PER_USER_APP} threads per app)"),
        )
        .fix("Delete an older thread before starting a new one."));
    }
    let id = Uuid::now_v7();
    let row: Value = sqlx::query_scalar(
        "INSERT INTO threads (id, app_id, principal_id, title, system_prompt, default_model)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING jsonb_build_object(
             'id', id,
             'title', title,
             'system_prompt', system_prompt,
             'default_model', default_model,
             'created_at', created_at,
             'updated_at', updated_at,
             'messages', '[]'::jsonb
         )",
    )
    .bind(id)
    .bind(&app.app_id)
    .bind(app.session.principal.id)
    .bind(&safe_title)
    .bind(&safe_system)
    .bind(&default_model)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(row)))
}

#[utoipa::path(delete, path = "/_mw/api/v1/threads", tag = "threads", responses((status = 200, description = "Deleted all stored conversation threads owned by the caller in this app", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn remove_all(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
) -> ApiResult<Json<Value>> {
    // Works even when store_threads is disabled and without any model grant so callers can
    // erase their stored history after an operator opts the app out.
    let mut conn = state.kernel.db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, app.session.principal.id, &app.app_id).await? {
        return Err(ctx.err(Code::Forbidden));
    }
    let deleted = sqlx::query("DELETE FROM threads WHERE app_id = $1 AND principal_id = $2")
        .bind(&app.app_id)
        .bind(app.session.principal.id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    Ok(Json(json!({ "deleted": deleted })))
}

#[utoipa::path(get, path = "/_mw/api/v1/threads/{id}", tag = "threads", params(("id" = String, Path)), responses((status = 200, description = "Thread metadata and ordered messages", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn get(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(id): PathArgs<Uuid>,
) -> ApiResult<Json<Value>> {
    require_threads_enabled(&state, &app.app_id, app.session.principal.id).await?;
    let row: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                  'id', t.id,
                  'title', t.title,
                  'system_prompt', t.system_prompt,
                  'default_model', t.default_model,
                  'active_turn', (t.active_turn_id IS NOT NULL AND t.active_turn_expires_at > now()),
                  'created_at', t.created_at,
                  'updated_at', t.updated_at,
                  'messages', COALESCE((
                      SELECT jsonb_agg(jsonb_build_object(
                          'id', m.id,
                          'parent_id', m.parent_id,
                          'seq', m.seq,
                          'role', m.role,
                          'content', m.content,
                          'request_id', m.request_id,
                          'resource_id', m.resource_id,
                          'finish_reason', m.finish_reason,
                          'input_tokens', m.input_tokens,
                          'output_tokens', m.output_tokens,
                          'created_at', m.created_at
                      ) ORDER BY m.seq ASC)
                        FROM thread_messages m
                       WHERE m.thread_id = t.id
                  ), '[]'::jsonb)
                )
           FROM threads t
          WHERE t.id = $1 AND t.app_id = $2 AND t.principal_id = $3",
    )
    .bind(id)
    .bind(&app.app_id)
    .bind(app.session.principal.id)
    .fetch_optional(&state.kernel.db)
    .await?;
    row.map(Json).ok_or_else(|| ctx.err(Code::NotFound))
}

#[utoipa::path(patch, path = "/_mw/api/v1/threads/{id}", tag = "threads", params(("id" = String, Path)), request_body = UpdateThreadBody, responses((status = 200, description = "Updated thread metadata", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn update(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(id): PathArgs<Uuid>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let parsed: UpdateThreadBody = crate::body::parse_plain(&body, "thread")?;
    let mut new_title = match parsed.title {
        Some(ref t) => Some(validate_title(t)?),
        None => None,
    };
    let (set_model, new_model) = match parsed.default_model {
        Some(opt) => (true, validate_default_model(opt.as_deref())?),
        None => (false, None),
    };
    if new_title.is_none() && !set_model {
        return Err(ApiError::validation("provide title or default_model to update"));
    }
    require_threads_enabled(&state, &app.app_id, app.session.principal.id).await?;
    if let Some(title) = new_title.take() {
        let mut none_sys: Option<String> = None;
        let mut title_msg = vec![Message::text(Role::User, title)];
        crate::guardrails::runtime::evaluate_input(
            &state,
            GuardCaller {
                request_id: ctx.id,
                app_id: &app.app_id,
                principal_id: app.session.principal.id,
                api_key_id: None,
            },
            &mut none_sys,
            &mut title_msg,
            &mut [],
        )
        .await?;
        new_title = Some(validate_title(&redact_for_storage(&title_msg[0].content)?)?);
    }
    let mut tx = state.kernel.db.begin().await?;
    let _gen = require_threads_enabled_in(&mut tx, &app.app_id, app.session.principal.id).await?;
    let row: Option<Value> = sqlx::query_scalar(
        "UPDATE threads
            SET title = COALESCE($4, title),
                default_model = CASE WHEN $5 THEN $6 ELSE default_model END,
                updated_at = now()
          WHERE id = $1 AND app_id = $2 AND principal_id = $3
          RETURNING jsonb_build_object(
              'id', id,
              'title', title,
              'system_prompt', system_prompt,
              'default_model', default_model,
              'created_at', created_at,
              'updated_at', updated_at
          )",
    )
    .bind(id)
    .bind(&app.app_id)
    .bind(app.session.principal.id)
    .bind(new_title)
    .bind(set_model)
    .bind(new_model)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(ctx.err(Code::NotFound));
    };
    tx.commit().await?;
    Ok(Json(row))
}

#[utoipa::path(delete, path = "/_mw/api/v1/threads/{id}", tag = "threads", params(("id" = String, Path)), responses((status = 200, description = "Deleted thread and its messages", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn remove(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(id): PathArgs<Uuid>,
) -> ApiResult<Json<Value>> {
    let mut conn = state.kernel.db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, app.session.principal.id, &app.app_id).await? {
        return Err(ctx.err(Code::Forbidden));
    }
    let deleted = sqlx::query("DELETE FROM threads WHERE id = $1 AND app_id = $2 AND principal_id = $3")
        .bind(id)
        .bind(&app.app_id)
        .bind(app.session.principal.id)
        .execute(&mut *conn)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(ctx.err(Code::NotFound));
    }
    Ok(Json(json!({ "deleted": true, "id": id })))
}
