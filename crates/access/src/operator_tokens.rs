//! Scoped operator access token management (`/api/v1/admin/operator-tokens*`) and host CLI minting.

use axum::{Json, extract::State, http::StatusCode};
use base64::Engine;
use kernel::{
    ApiError, ApiResult, Body, Code, Kernel, Params, PathArgs,
    audit::{self, Event, Outcome},
    context::{Operator, OperatorScope, RequestCtx, SessionAuth},
    page_limit, sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AccessState;

const MAX_TOKEN_NAME_CHARS: usize = 80;
const DEFAULT_TTL_HOURS: i64 = 8;
const MAX_TTL_HOURS: i64 = 720;

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    include_revoked: Option<bool>,
    limit: Option<i64>,
    cursor: Option<Uuid>,
}

/// Request body to mint a scoped operator access token (`POST /api/v1/admin/operator-tokens`).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateOperatorTokenRequest {
    pub name: String,
    #[serde(default)]
    pub scopes: Option<Vec<OperatorScope>>,
    #[serde(default)]
    pub ttl_hours: Option<i64>,
}

/// Stored metadata for an operator token (secret hashes are never returned).
#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
pub struct OperatorTokenRecord {
    #[schema(value_type = String)]
    pub id: Uuid,
    pub name: String,
    pub token_prefix: String,
    #[schema(value_type = String)]
    pub principal_id: Uuid,
    pub scopes: Vec<OperatorScope>,
    #[schema(value_type = String)]
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    #[schema(value_type = Option<String>)]
    #[serde(with = "time::serde::rfc3339::option")]
    pub revoked_at: Option<OffsetDateTime>,
    #[schema(value_type = Option<String>)]
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_used_at: Option<OffsetDateTime>,
    #[schema(value_type = String)]
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Response body listing operator tokens.
#[derive(Debug, Serialize, ToSchema)]
pub struct OperatorTokenListResponse {
    pub items: Vec<OperatorTokenRecord>,
    #[schema(value_type = Option<String>)]
    pub next_cursor: Option<Uuid>,
}

/// Response body when creating an operator token, including the one-time plaintext secret.
#[derive(Debug, Serialize, ToSchema)]
pub struct CreatedOperatorToken {
    pub token: String,
    #[schema(value_type = String)]
    pub id: Uuid,
    pub name: String,
    pub token_prefix: String,
    #[schema(value_type = String)]
    pub principal_id: Uuid,
    pub scopes: Vec<OperatorScope>,
    #[schema(value_type = String)]
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    #[schema(value_type = Option<String>)]
    #[serde(with = "time::serde::rfc3339::option")]
    pub revoked_at: Option<OffsetDateTime>,
    #[schema(value_type = Option<String>)]
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_used_at: Option<OffsetDateTime>,
    #[schema(value_type = String)]
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Response body for `POST /api/v1/admin/operator-tokens/{id}/revoke`.
#[derive(Debug, Serialize, ToSchema)]
pub struct RevokeOperatorTokenResponse {
    #[schema(value_type = String)]
    pub id: Uuid,
    pub revoked: bool,
}

/// Response body for `POST /api/v1/admin/operator-tokens/revoke-self`.
#[derive(Debug, Serialize, ToSchema)]
pub struct RevokeSelfResponse {
    pub revoked: bool,
    pub token_prefix: String,
}

fn validate_params(
    raw_name: &str,
    raw_scopes: Option<&[OperatorScope]>,
    raw_ttl_hours: Option<i64>,
) -> ApiResult<(String, Vec<OperatorScope>, i64)> {
    let name = raw_name.trim();
    if name.is_empty() || name.chars().count() > MAX_TOKEN_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(
            ApiError::validation("name must be 1-80 characters without control characters").field("/name"),
        );
    }
    let ttl_hours = raw_ttl_hours.unwrap_or(DEFAULT_TTL_HOURS);
    if !(1..=MAX_TTL_HOURS).contains(&ttl_hours) {
        return Err(ApiError::validation("ttl_hours must be between 1 and 720").field("/ttl_hours"));
    }
    let requested_scopes = match raw_scopes {
        Some([]) => {
            return Err(ApiError::validation("scopes must list at least one scope").field("/scopes"));
        }
        Some(s) => s.to_vec(),
        None => vec![OperatorScope::AdminRead],
    };
    let mut scopes = Vec::with_capacity(requested_scopes.len());
    for scope in requested_scopes {
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    Ok((name.to_owned(), scopes, ttl_hours))
}

#[allow(clippy::too_many_arguments)]
async fn insert_operator_token(
    tx: &mut PgConnection,
    principal_id: Uuid,
    created_by: Option<Uuid>,
    request_id: Option<Uuid>,
    name: &str,
    scopes: &[OperatorScope],
    ttl_hours: i64,
    source: &str,
) -> Result<CreatedOperatorToken, sqlx::Error> {
    let id = Uuid::now_v7();
    let prefix_rand = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 6]>());
    let token_prefix = format!("kko_{prefix_rand}");
    let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 24]>());
    let full_token = format!("{token_prefix}.{secret}");
    let secret_hash = sha256_hex(&full_token);
    let expires_at = OffsetDateTime::now_utc() + time::Duration::hours(ttl_hours);

    let record: OperatorTokenRecord = sqlx::query_as(
        "INSERT INTO operator_tokens
            (id, principal_id, name, token_prefix, secret_hash, scopes, expires_at, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         RETURNING id, name, token_prefix, principal_id, scopes, expires_at, revoked_at, last_used_at, created_at",
    )
    .bind(id)
    .bind(principal_id)
    .bind(name)
    .bind(&token_prefix)
    .bind(&secret_hash)
    .bind(scopes)
    .bind(expires_at)
    .bind(created_by)
    .fetch_one(&mut *tx)
    .await?;

    let target_id = id.to_string();
    let scope_strs: Vec<&'static str> = scopes.iter().copied().map(OperatorScope::as_str).collect();
    let event = Event {
        actor: created_by,
        action: "operator_token.create",
        target_kind: "operator_token",
        target_id: &target_id,
        outcome: Outcome::Success,
        request_id,
        detail: json!({
            "source": source,
            "token_prefix": record.token_prefix,
            "principal_id": record.principal_id,
            "scopes": scope_strs,
            "expires_at": record.expires_at,
        }),
    };
    audit::record(&mut *tx, event).await?;

    Ok(CreatedOperatorToken {
        token: full_token,
        id: record.id,
        name: record.name,
        token_prefix: record.token_prefix,
        principal_id: record.principal_id,
        scopes: record.scopes,
        expires_at: record.expires_at,
        revoked_at: record.revoked_at,
        last_used_at: record.last_used_at,
        created_at: record.created_at,
    })
}

/// Host CLI `mint-operator-token`: mint a scoped `kko_...` token for an enabled operator.
pub async fn mint_operator_token(
    kernel: &Kernel,
    issuer: &str,
    subject: &str,
    name: &str,
    scopes: &[OperatorScope],
    ttl_hours: i64,
) -> Result<CreatedOperatorToken, String> {
    let issuer = issuer.trim_end_matches('/');
    if issuer.is_empty() || subject.is_empty() {
        return Err("issuer and subject are required".into());
    }
    let (name, scopes, ttl_hours) = validate_params(name, Some(scopes), Some(ttl_hours))
        .map_err(|e| e.message.unwrap_or_else(|| "invalid token parameters".into()))?;

    let mut tx = kernel.db.begin().await.map_err(|e| e.to_string())?;
    let row: Option<(Uuid, bool, bool)> = sqlx::query_as(
        "SELECT id, is_operator, disabled_at IS NOT NULL
           FROM principals
          WHERE issuer = $1 AND subject = $2
          FOR SHARE",
    )
    .bind(issuer)
    .bind(subject)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let Some((principal_id, is_operator, disabled)) = row else {
        return Err(format!(
            "principal not found for issuer '{issuer}' and subject '{subject}'"
        ));
    };
    if disabled {
        return Err("principal is disabled".into());
    }
    if !is_operator {
        return Err("principal is not an operator".into());
    }

    let created = insert_operator_token(
        &mut tx,
        principal_id,
        None,
        None,
        &name,
        &scopes,
        ttl_hours,
        "cli",
    )
    .await
    .map_err(|e| format!("cannot mint operator token: {e}"))?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(created)
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/operator-tokens",
    tag = "operator_tokens",
    responses(
        (status = 200, description = "Operator tokens (secret hashes excluded)", body = OperatorTokenListResponse),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn list(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<OperatorTokenListResponse>> {
    if !matches!(actor.auth, SessionAuth::Cookie) {
        return Err(ctx.err(Code::Forbidden));
    }
    let limit = page_limit(q.limit);
    let fetch_limit = limit.saturating_add(1);
    let include_revoked = q.include_revoked.unwrap_or(true);
    let mut items: Vec<OperatorTokenRecord> = sqlx::query_as(
        "SELECT id, name, token_prefix, principal_id, scopes, expires_at, revoked_at, last_used_at, created_at
           FROM operator_tokens
          WHERE ($1::bool OR revoked_at IS NULL)
            AND ($2::uuid IS NULL OR id < $2)
          ORDER BY id DESC
          LIMIT $3",
    )
    .bind(include_revoked)
    .bind(q.cursor)
    .bind(fetch_limit)
    .fetch_all(&st.kernel.db)
    .await?;
    let next_cursor = if items.len() as i64 > limit {
        items.truncate(usize::try_from(limit).unwrap_or(items.len()));
        items.last().map(|row| row.id)
    } else {
        None
    };
    Ok(Json(OperatorTokenListResponse { items, next_cursor }))
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/operator-tokens",
    tag = "operator_tokens",
    request_body = CreateOperatorTokenRequest,
    responses(
        (status = 201, description = "Created operator token with one-time plaintext secret", body = CreatedOperatorToken),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn create(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    Body(body): Body<CreateOperatorTokenRequest>,
) -> ApiResult<(StatusCode, Json<CreatedOperatorToken>)> {
    if !matches!(actor.auth, SessionAuth::Cookie) {
        return Err(ctx.err(Code::Forbidden));
    }
    let (name, scopes, ttl_hours) = validate_params(&body.name, body.scopes.as_deref(), body.ttl_hours)?;
    let mut tx = st.kernel.db.begin().await?;
    // Serialize cookie minting against concurrent principal disable/demotion revocations.
    let eligible: Option<bool> = sqlx::query_scalar(
        "SELECT is_operator AND disabled_at IS NULL
           FROM principals
          WHERE id = $1
          FOR SHARE",
    )
    .bind(actor.principal.id)
    .fetch_optional(&mut *tx)
    .await?;
    if eligible != Some(true) {
        return Err(ctx.err(Code::Forbidden));
    }
    let created = insert_operator_token(
        &mut tx,
        actor.principal.id,
        Some(actor.principal.id),
        Some(ctx.id),
        &name,
        &scopes,
        ttl_hours,
        "api",
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(created)))
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/operator-tokens/{id}/revoke",
    tag = "operator_tokens",
    params(("id" = String, Path)),
    responses(
        (status = 200, description = "Revoked operator token", body = RevokeOperatorTokenResponse),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn revoke(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    PathArgs(id): PathArgs<Uuid>,
) -> ApiResult<Json<RevokeOperatorTokenResponse>> {
    if !matches!(actor.auth, SessionAuth::Cookie) {
        return Err(ctx.err(Code::Forbidden));
    }
    let mut tx = st.kernel.db.begin().await?;
    let row: Option<(bool, String)> = sqlx::query_as(
        "SELECT revoked_at IS NULL, token_prefix FROM operator_tokens WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((was_active, token_prefix)) = row else {
        return Err(ctx.err(Code::NotFound));
    };
    sqlx::query("UPDATE operator_tokens SET revoked_at = COALESCE(revoked_at, now()) WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if was_active {
        let target_id = id.to_string();
        audit::record(
            &mut *tx,
            Event::success(
                actor.principal.id,
                ctx.id,
                "operator_token.revoke",
                ("operator_token", &target_id),
                json!({ "token_prefix": token_prefix }),
            ),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(Json(RevokeOperatorTokenResponse { id, revoked: true }))
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/operator-tokens/revoke-self",
    tag = "operator_tokens",
    responses(
        (status = 200, description = "Revoked the presented operator token", body = RevokeSelfResponse),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn revoke_self(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
) -> ApiResult<Json<RevokeSelfResponse>> {
    let SessionAuth::OperatorToken {
        token_id,
        token_prefix,
        ..
    } = actor.auth
    else {
        return Err(ApiError::validation(
            "revoke-self requires an operator bearer token.",
        ));
    };
    let mut tx = st.kernel.db.begin().await?;
    let was_active: Option<bool> =
        sqlx::query_scalar("SELECT revoked_at IS NULL FROM operator_tokens WHERE id = $1 FOR UPDATE")
            .bind(token_id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(was_active) = was_active {
        sqlx::query("UPDATE operator_tokens SET revoked_at = COALESCE(revoked_at, now()) WHERE id = $1")
            .bind(token_id)
            .execute(&mut *tx)
            .await?;
        if was_active {
            let target_id = token_id.to_string();
            audit::record(
                &mut *tx,
                Event::success(
                    actor.principal.id,
                    ctx.id,
                    "operator_token.revoke_self",
                    ("operator_token", &target_id),
                    json!({ "token_prefix": token_prefix }),
                ),
            )
            .await?;
        }
    }
    tx.commit().await?;
    Ok(Json(RevokeSelfResponse {
        revoked: true,
        token_prefix,
    }))
}
