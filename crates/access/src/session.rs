//! Server-side sessions: creation, cookie handling, per-request lookup and CSRF enforcement.
//!
//! A session is bound to the host and origin kind it was created on. A cookie presented on
//! any other host, or for another kind or app, is ignored rather than rejected.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, Code, Config, Kernel,
    context::{Principal, RequestCtx, Session, SessionKind},
    sha256_hex,
};
use uuid::Uuid;

use crate::random_token;

pub(crate) const SESSION_COOKIE: &str = "__Host-mw_session";
pub(crate) const LOGIN_COOKIE: &str = "__Host-mw_login";

/// `Set-Cookie` value for a cookie scoped to the whole host (`Path=/`, no `Domain`).
pub(crate) fn host_cookie(config: &Config, name: &str, value: &str, max_age: u64) -> HeaderValue {
    let secure = if config.secure_cookies() { "; Secure" } else { "" };
    let raw = format!("{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}");
    // Names are constants and values are URL-safe base64, so this cannot fail in practice.
    HeaderValue::from_str(&raw).unwrap_or_else(|_| HeaderValue::from_static("invalid=; Max-Age=0"))
}

/// `Set-Cookie` value carrying a new session token, valid for the configured session TTL.
pub fn session_cookie(config: &Config, token: &str) -> HeaderValue {
    host_cookie(
        config,
        config.cookie_name(SESSION_COOKIE),
        token,
        config.limits.session_ttl_secs,
    )
}

/// `Set-Cookie` value that removes the session cookie.
pub fn clear_session_cookie(config: &Config) -> HeaderValue {
    host_cookie(config, config.cookie_name(SESSION_COOKIE), "", 0)
}

pub(crate) fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
        .filter(|v| !v.is_empty())
}

/// Create a session row and return `(cookie_token, csrf_token)`. Only the token's SHA-256 is
/// stored. `host` must be the origin host the cookie will be set on; `app_id` is required for
/// app sessions and optional for preview sessions.
pub async fn create_session(
    kernel: &Kernel,
    principal_id: Uuid,
    kind: SessionKind,
    app_id: Option<&str>,
    host: &str,
) -> Result<(String, String), ApiError> {
    let mut conn = kernel.db.acquire().await?;
    insert_session(&mut conn, &kernel.config, principal_id, kind, app_id, host).await
}

pub(crate) async fn insert_session(
    conn: &mut sqlx::PgConnection,
    config: &Config,
    principal_id: Uuid,
    kind: SessionKind,
    app_id: Option<&str>,
    host: &str,
) -> Result<(String, String), ApiError> {
    let token = random_token();
    let csrf = random_token();
    let ttl = i64::try_from(config.limits.session_ttl_secs).unwrap_or(i64::MAX);
    sqlx::query(
        "INSERT INTO sessions (id, token_hash, principal_id, kind, app_id, host, csrf_token, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, now() + make_interval(secs => $8))",
    )
    .bind(Uuid::now_v7())
    .bind(sha256_hex(&token))
    .bind(principal_id)
    .bind(kind)
    .bind(app_id)
    .bind(host)
    .bind(&csrf)
    .bind(ttl as f64)
    .execute(&mut *conn)
    .await?;
    Ok((token, csrf))
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    kind: SessionKind,
    app_id: Option<String>,
    host: String,
    csrf_token: String,
    stale: bool,
    principal_id: Uuid,
    issuer: String,
    subject: String,
    display_name: Option<String>,
    is_operator: bool,
}

/// Look up the session for this request. Unknown, expired, revoked or misbound cookies yield
/// `None`. The principal is read in the same query so operator status is always current.
async fn load(kernel: &Kernel, ctx: &RequestCtx, headers: &HeaderMap) -> Result<Option<Session>, ApiError> {
    let Some(token) = read_cookie(headers, kernel.config.cookie_name(SESSION_COOKIE)) else {
        return Ok(None);
    };
    let row: Option<Row> = sqlx::query_as(
        "SELECT s.id, s.kind, s.app_id, s.host, s.csrf_token,
                s.last_seen_at < now() - interval '60 seconds' AS stale,
                p.id AS principal_id, p.issuer, p.subject, p.display_name, p.is_operator
           FROM sessions s JOIN principals p ON p.id = s.principal_id
          WHERE s.token_hash = $1 AND s.revoked_at IS NULL AND s.expires_at > now()",
    )
    .bind(sha256_hex(&token))
    .fetch_optional(&kernel.db)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let bound = row.host == ctx.origin.host
        && row.kind == SessionKind::from(ctx.origin.kind)
        && (row.kind != SessionKind::App || row.app_id.as_deref() == ctx.app_id());
    if !bound {
        return Ok(None);
    }
    if row.stale {
        // Touch at most once a minute per session; a failure here never blocks the request.
        let touched = sqlx::query("UPDATE sessions SET last_seen_at = now() WHERE id = $1")
            .bind(row.id)
            .execute(&kernel.db)
            .await;
        if let Err(e) = touched {
            tracing::warn!(error = %e, "session last_seen update failed");
        }
    }
    Ok(Some(Session {
        id: row.id,
        principal: Principal {
            id: row.principal_id,
            issuer: row.issuer,
            subject: row.subject,
            display_name: row.display_name,
            is_operator: row.is_operator,
        },
        kind: row.kind,
        app_id: row.app_id,
        host: row.host,
        csrf_token: row.csrf_token,
    }))
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A mutation carrying a session must present the session's CSRF token and come from the
/// session's own origin.
fn csrf_ok(ctx: &RequestCtx, session: &Session, headers: &HeaderMap) -> bool {
    let token = headers.get("x-csrf-token").map(HeaderValue::as_bytes);
    let token_ok = token.is_some_and(|t| constant_time_eq(t, session.csrf_token.as_bytes()));
    let origin_ok = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|o| o.trim_end_matches('/') == ctx.origin.public_url.trim_end_matches('/'));
    token_ok && origin_ok
}

/// Middleware: attach `Option<Session>` to every request and enforce CSRF on mutations that
/// carry a session. Must run inside `kernel::context::resolve_origin`.
pub async fn session_layer(State(kernel): State<Kernel>, mut req: Request, next: Next) -> Response {
    let Some(ctx) = req.extensions().get::<RequestCtx>().cloned() else {
        return ApiError::internal("session layer ran before origin resolution").into_response();
    };
    let session = match load(&kernel, &ctx, req.headers()).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let mutation = matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if let Some(s) = &session
        && mutation
        && !csrf_ok(&ctx, s, req.headers())
    {
        return ctx.err(Code::CsrfFailed).into_response();
    }
    req.extensions_mut().insert(session);
    next.run(req).await
}
