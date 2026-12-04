//! Virtual API key management routes (`/api/v1/admin/api-keys*`).

use axum::{Json, extract::State, http::StatusCode};
use base64::Engine;
use kernel::{
    ApiError, ApiResult, Body, Code, Params, PathArgs,
    audit::{self, Event},
    authz::Operation,
    context::{Operator, RequestCtx},
    id::is_valid_id,
    page_limit, sha256_hex,
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AccessState;

const MAX_KEY_NAME_CHARS: usize = 80;
const MAX_RPM_LIMIT: i32 = 100_000;
const MAX_TPM_LIMIT: i32 = 100_000_000;
const MAX_EXPIRY_DAYS: i32 = 3650;

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    app_id: Option<String>,
    principal_id: Option<Uuid>,
    include_revoked: Option<bool>,
    limit: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/api-keys",
    tag = "api_keys",
    responses(
        (status = 200, description = "Virtual API keys (secret hashes excluded)", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn list(
    State(st): State<AccessState>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(app_id) = q.app_id.as_deref()
        && !is_valid_id(app_id)
    {
        return Err(kernel::id::invalid_id());
    }
    let limit = page_limit(q.limit);
    let include_revoked = q.include_revoked.unwrap_or(false);
    let items: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'id', k.id,
                'name', k.name,
                'key_prefix', k.key_prefix,
                'principal_id', k.principal_id,
                'principal_subject', p.subject,
                'principal_display_name', p.display_name,
                'app_id', k.app_id,
                'scopes', k.scopes,
                'rpm_limit', k.rpm_limit,
                'tpm_limit', k.tpm_limit,
                'monthly_budget_micros', k.monthly_budget_micros,
                'expires_at', k.expires_at,
                'revoked_at', k.revoked_at,
                'last_used_at', k.last_used_at,
                'created_at', k.created_at
            )
           FROM api_keys k
           JOIN principals p ON p.id = k.principal_id
          WHERE ($1::text IS NULL OR k.app_id = $1)
            AND ($2::uuid IS NULL OR k.principal_id = $2)
            AND ($3::bool OR k.revoked_at IS NULL)
          ORDER BY k.created_at DESC, k.id DESC
          LIMIT $4",
    )
    .bind(q.app_id)
    .bind(q.principal_id)
    .bind(include_revoked)
    .bind(limit)
    .fetch_all(&st.kernel.db)
    .await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewApiKey {
    name: String,
    app_id: String,
    principal_id: Uuid,
    #[serde(default)]
    scopes: Option<Vec<Operation>>,
    #[serde(default)]
    rpm_limit: Option<i32>,
    #[serde(default)]
    tpm_limit: Option<i32>,
    #[serde(default)]
    monthly_budget_micros: Option<i64>,
    #[serde(default)]
    expires_in_days: Option<i32>,
}

fn validate_create(body: &NewApiKey) -> ApiResult<(String, Vec<String>, Option<OffsetDateTime>)> {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > MAX_KEY_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(
            ApiError::validation("name must be 1-80 characters without control characters").field("/name"),
        );
    }
    if !is_valid_id(&body.app_id) {
        return Err(ApiError::validation(kernel::id::ID_RULE).field("/app_id"));
    }
    if let Some(rpm) = body.rpm_limit
        && !(1..=MAX_RPM_LIMIT).contains(&rpm)
    {
        return Err(ApiError::validation("rpm_limit must be between 1 and 100000").field("/rpm_limit"));
    }
    if let Some(tpm) = body.tpm_limit
        && !(1..=MAX_TPM_LIMIT).contains(&tpm)
    {
        return Err(ApiError::validation("tpm_limit must be between 1 and 100000000").field("/tpm_limit"));
    }
    if let Some(budget) = body.monthly_budget_micros
        && budget < 0
    {
        return Err(
            ApiError::validation("monthly_budget_micros cannot be negative").field("/monthly_budget_micros")
        );
    }
    let expires_at = match body.expires_in_days {
        Some(days) => {
            if !(1..=MAX_EXPIRY_DAYS).contains(&days) {
                return Err(ApiError::validation("expires_in_days must be between 1 and 3650")
                    .field("/expires_in_days"));
            }
            Some(OffsetDateTime::now_utc() + time::Duration::days(i64::from(days)))
        }
        None => None,
    };
    let ops = body
        .scopes
        .clone()
        .unwrap_or_else(|| vec![Operation::ModelGenerate, Operation::ModelEmbed]);
    if ops.is_empty() {
        return Err(ApiError::validation("scopes must list at least one operation").field("/scopes"));
    }
    let mut scopes = Vec::new();
    for op in ops {
        if !matches!(
            op,
            Operation::ModelGenerate
                | Operation::ModelEmbed
                | Operation::SqlQuery
                | Operation::SearchQuery
                | Operation::VectorSearch
                | Operation::McpCall
        ) {
            return Err(ApiError::validation(
                "API keys support model.generate, model.embed, sql.query, search.query, vector.search, or mcp.call scopes",
            )
            .field("/scopes"));
        }
        let s = op.as_str().to_owned();
        if !scopes.contains(&s) {
            scopes.push(s);
        }
    }
    Ok((name.to_owned(), scopes, expires_at))
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/api-keys",
    tag = "api_keys",
    request_body = serde_json::Value,
    responses(
        (status = 201, description = "Created key with one-time plaintext token", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn create(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    Body(body): Body<NewApiKey>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let (name, scopes, expires_at) = validate_create(&body)?;

    let id = Uuid::now_v7();
    let prefix_rand = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 6]>());
    let key_prefix = format!("kkp_{prefix_rand}");
    let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 24]>());
    let full_token = format!("{key_prefix}.{secret}");
    let secret_hash = sha256_hex(&full_token);

    let mut tx = st.kernel.db.begin().await?;
    // Share-lock parent rows inside the transaction so concurrent deletion produces 404, not 500.
    let app_exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM apps WHERE id = $1 FOR SHARE")
        .bind(&body.app_id)
        .fetch_optional(&mut *tx)
        .await?;
    if app_exists.is_none() {
        return Err(ApiError::new(Code::NotFound)
            .field("/app_id")
            .fix("Choose an existing app_id."));
    }
    let principal_exists: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM principals WHERE id = $1 FOR SHARE")
            .bind(body.principal_id)
            .fetch_optional(&mut *tx)
            .await?;
    if principal_exists.is_none() {
        return Err(ApiError::new(Code::NotFound)
            .field("/principal_id")
            .fix("Choose an existing principal_id."));
    }

    let inserted: Result<Value, sqlx::Error> = sqlx::query_scalar(
        "INSERT INTO api_keys
            (id, name, key_prefix, secret_hash, principal_id, app_id, scopes,
             rpm_limit, tpm_limit, monthly_budget_micros, expires_at, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         RETURNING jsonb_build_object(
             'id', id,
             'name', name,
             'key_prefix', key_prefix,
             'principal_id', principal_id,
             'app_id', app_id,
             'scopes', scopes,
             'rpm_limit', rpm_limit,
             'tpm_limit', tpm_limit,
             'monthly_budget_micros', monthly_budget_micros,
             'expires_at', expires_at,
             'revoked_at', revoked_at,
             'last_used_at', last_used_at,
             'created_at', created_at
         )",
    )
    .bind(id)
    .bind(&name)
    .bind(&key_prefix)
    .bind(&secret_hash)
    .bind(body.principal_id)
    .bind(&body.app_id)
    .bind(&scopes)
    .bind(body.rpm_limit)
    .bind(body.tpm_limit)
    .bind(body.monthly_budget_micros)
    .bind(expires_at)
    .bind(actor.principal.id)
    .fetch_one(&mut *tx)
    .await;
    let mut created = match inserted {
        Ok(v) => v,
        Err(e)
            if e.as_database_error()
                .is_some_and(|d| d.is_foreign_key_violation()) =>
        {
            return Err(ApiError::with_message(
                Code::NotFound,
                "App or principal not found.",
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let target_id = id.to_string();
    audit::record(
        &mut *tx,
        Event::success(
            actor.principal.id,
            ctx.id,
            "api_key.create",
            ("api_key", &target_id),
            json!({
                "key_prefix": key_prefix,
                "app_id": body.app_id,
                "principal_id": body.principal_id,
                "scopes": scopes,
                "rpm_limit": body.rpm_limit,
                "tpm_limit": body.tpm_limit,
                "monthly_budget_micros": body.monthly_budget_micros,
                "expires_at": created["expires_at"],
            }),
        ),
    )
    .await?;
    tx.commit().await?;
    if let Some(obj) = created.as_object_mut() {
        obj.insert("token".into(), Value::String(full_token));
    }
    Ok((StatusCode::CREATED, Json(created)))
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/api-keys/{id}/revoke",
    tag = "api_keys",
    params(("id" = String, Path)),
    responses(
        (status = 200, description = "Revoked key record", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn revoke(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    PathArgs(id): PathArgs<Uuid>,
) -> ApiResult<Json<Value>> {
    let mut tx = st.kernel.db.begin().await?;
    // Lock the key row so concurrent revokes serialize and emit at most one audit event.
    let was_active: Option<bool> =
        sqlx::query_scalar("SELECT revoked_at IS NULL FROM api_keys WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(was_active) = was_active else {
        return Err(ApiError::new(Code::NotFound));
    };
    let row: Value = sqlx::query_scalar(
        "UPDATE api_keys
            SET revoked_at = COALESCE(revoked_at, now())
          WHERE id = $1
         RETURNING jsonb_build_object(
             'id', id,
             'name', name,
             'key_prefix', key_prefix,
             'principal_id', principal_id,
             'app_id', app_id,
             'scopes', scopes,
             'rpm_limit', rpm_limit,
             'tpm_limit', tpm_limit,
             'monthly_budget_micros', monthly_budget_micros,
             'expires_at', expires_at,
             'revoked_at', revoked_at,
             'last_used_at', last_used_at,
             'created_at', created_at
         )",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if was_active {
        let target_id = id.to_string();
        audit::record(
            &mut *tx,
            Event::success(
                actor.principal.id,
                ctx.id,
                "api_key.revoke",
                ("api_key", &target_id),
                json!({ "key_prefix": row["key_prefix"] }),
            ),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(Json(row))
}
