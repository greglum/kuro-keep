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
    cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadCursor {
    Composite(OffsetDateTime, Uuid),
    LegacyId(Uuid),
}

fn encode_cursor(updated_at: OffsetDateTime, id: Uuid) -> String {
    format!("{}_{}", updated_at.unix_timestamp_nanos(), id)
}

fn invalid_cursor() -> ApiError {
    ApiError::validation("The cursor is invalid.")
        .field("/cursor")
        .fix("Send back the cursor of the previous page unchanged, or none for the first page.")
}

fn parse_cursor(raw: &str) -> ApiResult<ThreadCursor> {
    if let Ok(id) = Uuid::parse_str(raw) {
        return Ok(ThreadCursor::LegacyId(id));
    }
    let Some((ts_raw, id_raw)) = raw.split_once('_') else {
        return Err(invalid_cursor());
    };
    let nanos: i128 = ts_raw.parse().map_err(|_| invalid_cursor())?;
    let updated_at = OffsetDateTime::from_unix_timestamp_nanos(nanos).map_err(|_| invalid_cursor())?;
    let id = Uuid::parse_str(id_raw).map_err(|_| invalid_cursor())?;
    Ok(ThreadCursor::Composite(updated_at, id))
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
    let cursor_pair: Option<(OffsetDateTime, Uuid)> = match q.cursor.as_deref() {
        None => None,
        Some(raw) => match parse_cursor(raw)? {
            ThreadCursor::Composite(ts, id) => Some((ts, id)),
            ThreadCursor::LegacyId(cid) => {
                let Some(ts) = sqlx::query_scalar::<_, OffsetDateTime>(
                    "SELECT updated_at FROM threads WHERE id = $1 AND app_id = $2 AND principal_id = $3",
                )
                .bind(cid)
                .bind(&app.app_id)
                .bind(app.session.principal.id)
                .fetch_optional(&state.kernel.db)
                .await?
                else {
                    return Ok(Json(json!({ "items": [], "next_cursor": null })));
                };
                Some((ts, cid))
            }
        },
    };
    let rows: Vec<(OffsetDateTime, Uuid, Value)> = sqlx::query_as(
        "SELECT t.updated_at,
                t.id,
                jsonb_build_object(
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
    .bind(cursor_pair.map(|(ts, _)| ts))
    .bind(cursor_pair.map(|(_, id)| id))
    .bind(limit)
    .fetch_all(&state.kernel.db)
    .await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|(ts, id, _)| encode_cursor(*ts, *id)))
        .flatten();
    let items: Vec<Value> = rows.into_iter().map(|(_, _, item)| item).collect();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_cursor_round_trips_and_validates_inputs() {
        let id = Uuid::new_v4();
        for nanos in [1_700_000_000_123_456_789_i128, -123_456_789_i128] {
            let ts = OffsetDateTime::from_unix_timestamp_nanos(nanos).expect("timestamp");
            let encoded = encode_cursor(ts, id);
            assert_eq!(
                parse_cursor(&encoded).expect("composite"),
                ThreadCursor::Composite(ts, id)
            );
        }

        assert_eq!(
            parse_cursor(&id.to_string()).expect("legacy"),
            ThreadCursor::LegacyId(id),
            "legacy bare UUID cursor stays accepted"
        );

        let extra = format!("1700000000_{id}_extra");
        let bad_ts = format!("notanint_{id}");
        let overflow_ts = format!("999999999999999999999999999999_{id}");
        for bad in [
            "",
            "not-a-cursor",
            "1700000000",
            "1700000000_not-a-uuid",
            &bad_ts,
            &overflow_ts,
            &extra,
        ] {
            let err = parse_cursor(bad).expect_err(bad);
            assert_eq!(err.code, Code::ValidationFailed, "{bad}");
            assert_eq!(err.field.as_deref(), Some("/cursor"), "{bad}");
        }
    }
}
