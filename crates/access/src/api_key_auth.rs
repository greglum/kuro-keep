//! Virtual API key bearer verification, origin binding, and per-key RPM rate limiting for `/v1/*`.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use kernel::{
    Kernel,
    api_key::ApiKeyAuth,
    audit::{self, Actor},
    authz::Operation,
    config::OriginKind,
    context::{Principal, RequestCtx},
    sha256_hex,
};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::session::constant_time_eq;

const MAX_KEY_BUCKETS: usize = 10_000;

#[derive(Clone, Copy)]
struct RpmBucket {
    tokens: f64,
    cap: f64,
    at: Instant,
}

type BucketMap = HashMap<Uuid, RpmBucket>;

/// Shared state for `/v1/*` API key verification and per-key RPM limiting.
#[derive(Clone)]
pub struct ApiKeyAuthState {
    kernel: Kernel,
    buckets: Arc<Mutex<BucketMap>>,
}

impl ApiKeyAuthState {
    pub fn new(kernel: Kernel) -> Self {
        Self {
            kernel,
            buckets: Arc::default(),
        }
    }

    fn take_rpm(&self, key_id: Uuid, rpm: i32, now: Instant) -> Result<(), u64> {
        let cap = f64::from(rpm.max(1));
        let refill_per_sec = cap / 60.0;
        let mut map = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= MAX_KEY_BUCKETS && !map.contains_key(&key_id) {
            map.retain(|_, b| {
                let rate = b.cap / 60.0;
                (b.tokens + now.duration_since(b.at).as_secs_f64() * rate).min(b.cap) < b.cap
            });
            if map.len() >= MAX_KEY_BUCKETS
                && let Some(oldest) = map.iter().min_by_key(|(_, b)| b.at).map(|(k, _)| *k)
            {
                map.remove(&oldest);
            }
        }
        match map.get_mut(&key_id) {
            Some(b) => {
                b.cap = cap;
                b.tokens = (b.tokens + now.duration_since(b.at).as_secs_f64() * refill_per_sec).min(cap);
                b.at = now;
                if b.tokens >= 1.0 {
                    b.tokens -= 1.0;
                    Ok(())
                } else {
                    let wait = ((1.0 - b.tokens) / refill_per_sec).ceil().max(1.0);
                    Err(wait as u64)
                }
            }
            None => {
                map.insert(
                    key_id,
                    RpmBucket {
                        tokens: cap - 1.0,
                        cap,
                        at: now,
                    },
                );
                Ok(())
            }
        }
    }
}

#[derive(sqlx::FromRow)]
struct KeyRow {
    id: Uuid,
    name: String,
    key_prefix: String,
    secret_hash: String,
    app_id: String,
    app_enabled: bool,
    scopes: Vec<String>,
    rpm_limit: Option<i32>,
    monthly_budget_micros: Option<i64>,
    expires_at: Option<OffsetDateTime>,
    revoked_at: Option<OffsetDateTime>,
    last_used_stale: bool,
    principal_id: Uuid,
    issuer: String,
    subject: String,
    display_name: Option<String>,
    is_operator: bool,
}

fn openai_err(status: StatusCode, err_type: &str, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": message,
                "type": err_type,
                "param": null,
                "code": code,
            }
        })),
    )
        .into_response()
}

fn parse_bearer_token(headers: &HeaderMap) -> Option<(&str, &str)> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    if raw.len() < 7 || !raw[..7].eq_ignore_ascii_case("bearer ") {
        return None;
    }
    let token = raw[7..].trim();
    let (prefix, secret) = token.split_once('.')?;
    let suffix = prefix.strip_prefix("kgk_")?;
    let prefix_ok = suffix.len() == 8
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let secret_ok = (16..=128).contains(&secret.len()) && secret.is_ascii();
    (prefix_ok && secret_ok).then_some((token, prefix))
}

/// Authenticate `Authorization: Bearer kgk_...` on `/v1/*` and `/mcp` requests and enforce origin
/// binding and per-key RPM caps. Other paths pass straight through untouched.
pub async fn api_key_layer(State(state): State<ApiKeyAuthState>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if !path.starts_with("/v1/") && path != "/mcp" {
        return next.run(req).await;
    }
    let Some(ctx) = req.extensions().get::<RequestCtx>().cloned() else {
        return openai_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "internal",
            "Missing request context.",
        );
    };
    if ctx.origin.kind == OriginKind::Preview {
        return openai_err(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "not_found",
            "Not found.",
        );
    }
    let Some((token, prefix)) = parse_bearer_token(req.headers()) else {
        return openai_err(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "Invalid or missing API key.",
        );
    };

    let row: Option<KeyRow> = match sqlx::query_as(
        "SELECT k.id, k.name, k.key_prefix, k.secret_hash, k.app_id, a.enabled AS app_enabled,
                k.scopes, k.rpm_limit, k.monthly_budget_micros, k.expires_at, k.revoked_at,
                (k.last_used_at IS NULL OR k.last_used_at < now() - interval '60 seconds') AS last_used_stale,
                p.id AS principal_id, p.issuer, p.subject, p.display_name, p.is_operator
           FROM api_keys k
           JOIN principals p ON p.id = k.principal_id
           JOIN apps a ON a.id = k.app_id
          WHERE k.key_prefix = $1",
    )
    .bind(prefix)
    .fetch_optional(&state.kernel.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "api_key lookup failed");
            return openai_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "unavailable",
                "Service unavailable.",
            );
        }
    };

    let Some(row) = row else {
        return openai_err(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "Invalid API key.",
        );
    };

    let candidate_hash = sha256_hex(token);
    if !constant_time_eq(candidate_hash.as_bytes(), row.secret_hash.as_bytes()) {
        audit::refused_by(
            &state.kernel.db,
            Actor::Principal {
                id: row.principal_id,
                request: ctx.id,
            },
            "api_key.auth",
            ("api_key", prefix),
            json!({ "reason": "bad_secret" }),
        )
        .await;
        return openai_err(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "Invalid API key.",
        );
    }

    if row.revoked_at.is_some() {
        audit::refused_by(
            &state.kernel.db,
            Actor::Principal {
                id: row.principal_id,
                request: ctx.id,
            },
            "api_key.auth",
            ("api_key", prefix),
            json!({ "reason": "revoked" }),
        )
        .await;
        return openai_err(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "api_key_revoked",
            "This API key has been revoked.",
        );
    }

    if row.expires_at.is_some_and(|exp| exp <= OffsetDateTime::now_utc()) {
        audit::refused_by(
            &state.kernel.db,
            Actor::Principal {
                id: row.principal_id,
                request: ctx.id,
            },
            "api_key.auth",
            ("api_key", prefix),
            json!({ "reason": "expired" }),
        )
        .await;
        return openai_err(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "api_key_expired",
            "This API key has expired.",
        );
    }

    if !row.app_enabled {
        audit::refused_by(
            &state.kernel.db,
            Actor::Principal {
                id: row.principal_id,
                request: ctx.id,
            },
            "api_key.auth",
            ("api_key", prefix),
            json!({ "reason": "app_disabled" }),
        )
        .await;
        return openai_err(
            StatusCode::FORBIDDEN,
            "permission_error",
            "app_disabled",
            "The application bound to this API key is disabled.",
        );
    }

    if ctx.origin.kind == OriginKind::App && ctx.app_id() != Some(row.app_id.as_str()) {
        audit::refused_by(
            &state.kernel.db,
            Actor::Principal {
                id: row.principal_id,
                request: ctx.id,
            },
            "api_key.auth",
            ("api_key", prefix),
            json!({ "reason": "origin_mismatch" }),
        )
        .await;
        return openai_err(
            StatusCode::FORBIDDEN,
            "permission_error",
            "origin_mismatch",
            "This API key cannot be used on this application origin.",
        );
    }

    if let Some(rpm) = row.rpm_limit
        && let Err(retry_after) = state.take_rpm(row.id, rpm, Instant::now())
    {
        let mut resp = openai_err(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limit_exceeded",
            "Rate limit exceeded for this API key.",
        );
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    if row.last_used_stale
        && let Err(e) = sqlx::query("UPDATE api_keys SET last_used_at = now() WHERE id = $1")
            .bind(row.id)
            .execute(&state.kernel.db)
            .await
    {
        tracing::warn!(error = %e, "api_key last_used_at update failed");
    }

    let scopes = row
        .scopes
        .iter()
        .filter_map(|s| Operation::parse(s))
        .collect::<Vec<_>>();
    let auth = ApiKeyAuth {
        id: row.id,
        key_prefix: row.key_prefix,
        name: row.name,
        principal: Principal {
            id: row.principal_id,
            issuer: row.issuer,
            subject: row.subject,
            display_name: row.display_name,
            is_operator: row.is_operator,
        },
        app_id: row.app_id,
        scopes,
        rpm_limit: row.rpm_limit,
        monthly_budget_micros: row.monthly_budget_micros,
    };
    req.extensions_mut().insert(Some(auth));
    next.run(req).await
}
