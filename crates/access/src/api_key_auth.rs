//! Virtual API key bearer verification, origin binding, and per-key RPM rate limiting for `/v1/*` and `/mcp`.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use kernel::{
    Kernel,
    api_key::{
        ApiKeyAuth, GatewaySurface, HEADER_RATELIMIT_LIMIT, HEADER_RATELIMIT_REMAINING, HEADER_REQUEST_ID,
        classify_path, gateway_error_response as gateway_err, mcp_modern_headers,
    },
    audit::{self, Actor},
    authz::Operation,
    config::OriginKind,
    context::{Principal, RequestCtx},
    operator_token::{parse_prefixed_token, strip_bearer},
    ratelimit::TokenBuckets,
    sha256_hex,
};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::session::constant_time_eq;

const MAX_KEY_BUCKETS: usize = 10_000;
const API_KEY_AUTH_FAILURE_BURST: u32 = 30;
const API_KEY_AUTH_FAILURE_REFILL: u32 = 30;

/// Shared state for `/v1/*` and `/mcp` API key verification and per-key RPM limiting.
#[derive(Clone)]
pub struct ApiKeyAuthState {
    kernel: Kernel,
    buckets: Arc<TokenBuckets<Uuid>>,
    auth_failures: Arc<crate::ratelimit::RateLimiter>,
    auth_fail_audit: Arc<TokenBuckets<Uuid>>,
}

impl ApiKeyAuthState {
    pub fn new(kernel: Kernel) -> Self {
        Self {
            kernel,
            buckets: Arc::new(TokenBuckets::new(MAX_KEY_BUCKETS, Duration::from_secs(60))),
            auth_failures: Arc::new(crate::ratelimit::RateLimiter::new(
                API_KEY_AUTH_FAILURE_BURST,
                API_KEY_AUTH_FAILURE_REFILL,
                Duration::from_secs(60),
            )),
            auth_fail_audit: Arc::new(TokenBuckets::new(MAX_KEY_BUCKETS, Duration::from_secs(60))),
        }
    }

    fn take_rpm(&self, key_id: Uuid, rpm: i32, now: Instant) -> Result<u32, u64> {
        let cap = rpm.max(1).unsigned_abs();
        self.buckets.take_returning_remaining(key_id, cap, cap, now)
    }

    fn allow_fail_audit(&self, key_id: Uuid, now: Instant) -> bool {
        self.auth_fail_audit.take(key_id, 5, 5, now).is_ok()
    }

    async fn record_auth_failure(&self, row: &KeyRow, prefix: &str, request_id: Uuid, reason: &str) {
        if !self.allow_fail_audit(row.id, Instant::now()) {
            tracing::warn!(
                key_prefix = prefix,
                reason,
                "throttled api_key.auth failure audit write"
            );
            return;
        }
        audit::refused_by(
            &self.kernel.db,
            Actor::Principal {
                id: row.principal_id,
                request: request_id,
            },
            "api_key.auth",
            ("api_key", prefix),
            json!({ "reason": reason }),
        )
        .await;
    }
}

#[derive(sqlx::FromRow)]
struct KeyRow {
    id: Uuid,
    secret_hash: String,
    app_id: String,
    app_enabled: bool,
    scopes: Vec<String>,
    rpm_limit: Option<i32>,
    tpm_limit: Option<i32>,
    monthly_budget_micros: Option<i64>,
    expires_at: Option<OffsetDateTime>,
    revoked_at: Option<OffsetDateTime>,
    last_used_stale: bool,
    principal_id: Uuid,
    issuer: String,
    subject: String,
    display_name: Option<String>,
    is_operator: bool,
    principal_disabled: bool,
}

fn parse_raw_token(token: &str) -> Option<(&str, &str)> {
    parse_prefixed_token(token, "kkp_")
}

fn parse_api_key_scopes(raw_scopes: &[String]) -> Option<Vec<Operation>> {
    if raw_scopes.is_empty() {
        return None;
    }
    let mut scopes = Vec::with_capacity(raw_scopes.len());
    for raw in raw_scopes {
        let op = Operation::parse(raw)?;
        if !crate::api_keys::is_allowed_api_key_scope(op) {
            return None;
        }
        scopes.push(op);
    }
    Some(scopes)
}

fn collect_consistent_header_token<'a>(
    headers: &'a HeaderMap,
    name: &str,
    parse: impl Fn(&'a str) -> Option<(&'a str, &'a str)>,
    invalid_msg: &'static str,
) -> Result<Option<(&'a str, &'a str)>, &'static str> {
    let mut found: Option<(&'a str, &'a str)> = None;
    for val in headers.get_all(name) {
        let raw = val.to_str().map_err(|_| invalid_msg)?;
        let parsed = parse(raw).ok_or(invalid_msg)?;
        if let Some(prev) = found {
            if !constant_time_eq(prev.0.as_bytes(), parsed.0.as_bytes()) {
                return Err("Conflicting API key headers.");
            }
        } else {
            found = Some(parsed);
        }
    }
    Ok(found)
}

fn extract_gateway_token(headers: &HeaderMap, surface: GatewaySurface) -> Result<(&str, &str), &'static str> {
    let bearer = collect_consistent_header_token(
        headers,
        header::AUTHORIZATION.as_str(),
        |raw| strip_bearer(raw).and_then(parse_raw_token),
        "Invalid or missing API key.",
    )?;
    let x_api_key = if surface == GatewaySurface::Anthropic {
        collect_consistent_header_token(
            headers,
            "x-api-key",
            |raw| parse_raw_token(raw.trim()),
            "Invalid API key.",
        )?
    } else {
        None
    };

    match (bearer, x_api_key) {
        (Some(b), Some(x)) => {
            if !constant_time_eq(b.0.as_bytes(), x.0.as_bytes()) {
                return Err("Conflicting API key headers.");
            }
            Ok(b)
        }
        (Some(b), None) => Ok(b),
        (None, Some(x)) => Ok(x),
        (None, None) => Err("Invalid or missing API key."),
    }
}

/// MCP Streamable HTTP must refuse a present, invalid `Origin` (DNS rebinding). One header
/// naming this origin's public URL passes; no header passes, since non-browser clients send none.
fn mcp_origin_allowed(headers: &HeaderMap, public_url: &str) -> bool {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let Some(first) = values.next() else {
        return true;
    };
    values.next().is_none()
        && first
            .to_str()
            .is_ok_and(|o| o.trim_end_matches('/') == public_url.trim_end_matches('/'))
}

/// Authenticate `Authorization: Bearer kkp_...` on `/v1/*` and `/mcp`
/// requests, plus `x-api-key` on Anthropic `/v1/messages`, enforcing origin binding and RPM caps.
pub async fn api_key_layer(State(state): State<ApiKeyAuthState>, mut req: Request, next: Next) -> Response {
    let Some(surface) = classify_path(req.uri().path()) else {
        return next.run(req).await;
    };
    let mcp_modern = surface == GatewaySurface::Mcp && mcp_modern_headers(req.headers());
    let Some(ctx) = req.extensions().get::<RequestCtx>().cloned() else {
        return gateway_err(
            surface,
            mcp_modern,
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "internal",
            "Missing request context.",
        );
    };
    if ctx.origin.kind == OriginKind::Preview {
        return gateway_err(
            surface,
            mcp_modern,
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "not_found",
            "Not found.",
        );
    }
    // `2025-11-25` and `2026-07-28` allow an empty `403` for a refused Origin (`2025-03-26` sets
    // no body), and `2026-07-28` forbids the `-32002` the shared mapper would add, so the body
    // stays empty in both eras.
    if surface == GatewaySurface::Mcp && !mcp_origin_allowed(req.headers(), &ctx.origin.public_url) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(retry_after) = state.auth_failures.retry_after(&ctx) {
        let mut resp = gateway_err(
            surface,
            mcp_modern,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limit_exceeded",
            "Too many failed API key attempts. Try again shortly.",
        );
        for (name, val) in [
            (header::RETRY_AFTER, retry_after.to_string()),
            (
                header::HeaderName::from_static(HEADER_REQUEST_ID),
                ctx.id.to_string(),
            ),
        ] {
            if let Ok(v) = HeaderValue::from_str(&val) {
                resp.headers_mut().insert(name, v);
            }
        }
        return resp;
    }
    let (token, prefix) = match extract_gateway_token(req.headers(), surface) {
        Ok(pair) => pair,
        Err(msg) => {
            let headers = req.headers();
            if headers.contains_key(header::AUTHORIZATION) || headers.contains_key("x-api-key") {
                state.auth_failures.record_failure(&ctx);
            }
            return gateway_err(
                surface,
                mcp_modern,
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "invalid_api_key",
                msg,
            );
        }
    };

    let row: Option<KeyRow> = match sqlx::query_as(
        "SELECT k.id, k.secret_hash, k.app_id, a.enabled AS app_enabled,
                k.scopes, k.rpm_limit, k.tpm_limit, k.monthly_budget_micros, k.expires_at, k.revoked_at,
                (k.last_used_at IS NULL OR k.last_used_at < now() - interval '60 seconds') AS last_used_stale,
                p.id AS principal_id, p.issuer, p.subject, p.display_name, p.is_operator,
                p.disabled_at IS NOT NULL AS principal_disabled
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
            return gateway_err(
                surface,
                mcp_modern,
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "unavailable",
                "Service unavailable.",
            );
        }
    };

    let Some(row) = row else {
        state.auth_failures.record_failure(&ctx);
        return gateway_err(
            surface,
            mcp_modern,
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "Invalid API key.",
        );
    };

    let candidate_hash = sha256_hex(token);
    if !constant_time_eq(candidate_hash.as_bytes(), row.secret_hash.as_bytes()) {
        state.auth_failures.record_failure(&ctx);
        state
            .record_auth_failure(&row, prefix, ctx.id, "bad_secret")
            .await;
        return gateway_err(
            surface,
            mcp_modern,
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "Invalid API key.",
        );
    }

    if row.revoked_at.is_some() {
        state.auth_failures.record_failure(&ctx);
        state.record_auth_failure(&row, prefix, ctx.id, "revoked").await;
        return gateway_err(
            surface,
            mcp_modern,
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "api_key_revoked",
            "This API key has been revoked.",
        );
    }

    if row.expires_at.is_some_and(|exp| exp <= OffsetDateTime::now_utc()) {
        state.auth_failures.record_failure(&ctx);
        state.record_auth_failure(&row, prefix, ctx.id, "expired").await;
        return gateway_err(
            surface,
            mcp_modern,
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "api_key_expired",
            "This API key has expired.",
        );
    }

    if row.principal_disabled {
        state.auth_failures.record_failure(&ctx);
        state
            .record_auth_failure(&row, prefix, ctx.id, "principal_disabled")
            .await;
        return gateway_err(
            surface,
            mcp_modern,
            StatusCode::FORBIDDEN,
            "permission_error",
            "principal_disabled",
            "The person this API key belongs to is disabled.",
        );
    }

    if !row.app_enabled {
        state.auth_failures.record_failure(&ctx);
        state
            .record_auth_failure(&row, prefix, ctx.id, "app_disabled")
            .await;
        return gateway_err(
            surface,
            mcp_modern,
            StatusCode::FORBIDDEN,
            "permission_error",
            "app_disabled",
            "The application bound to this API key is disabled.",
        );
    }

    if ctx.origin.kind == OriginKind::App && ctx.app_id() != Some(row.app_id.as_str()) {
        state.auth_failures.record_failure(&ctx);
        state
            .record_auth_failure(&row, prefix, ctx.id, "origin_mismatch")
            .await;
        return gateway_err(
            surface,
            mcp_modern,
            StatusCode::FORBIDDEN,
            "permission_error",
            "origin_mismatch",
            "This API key cannot be used on this application origin.",
        );
    }

    let Some(scopes) = parse_api_key_scopes(&row.scopes) else {
        state.auth_failures.record_failure(&ctx);
        state
            .record_auth_failure(&row, prefix, ctx.id, "invalid_scope")
            .await;
        return gateway_err(
            surface,
            mcp_modern,
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "Invalid API key scope.",
        );
    };

    let (rpm_limit, rpm_remaining) = if let Some(rpm) = row.rpm_limit {
        match state.take_rpm(row.id, rpm, Instant::now()) {
            Ok(remaining) => (Some(rpm), Some(remaining)),
            Err(retry_after) => {
                let mut resp = gateway_err(
                    surface,
                    mcp_modern,
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limit_error",
                    "rate_limit_exceeded",
                    "Rate limit exceeded for this API key.",
                );
                for (name, val) in [
                    (header::RETRY_AFTER, retry_after.to_string()),
                    (
                        header::HeaderName::from_static(HEADER_RATELIMIT_LIMIT),
                        rpm.to_string(),
                    ),
                    (
                        header::HeaderName::from_static(HEADER_RATELIMIT_REMAINING),
                        "0".to_owned(),
                    ),
                    (
                        header::HeaderName::from_static(HEADER_REQUEST_ID),
                        ctx.id.to_string(),
                    ),
                ] {
                    if let Ok(v) = HeaderValue::from_str(&val) {
                        resp.headers_mut().insert(name, v);
                    }
                }
                return resp;
            }
        }
    } else {
        (None, None)
    };

    if row.last_used_stale
        && let Err(e) = sqlx::query("UPDATE api_keys SET last_used_at = now() WHERE id = $1")
            .bind(row.id)
            .execute(&state.kernel.db)
            .await
    {
        tracing::warn!(error = %e, "api_key last_used_at update failed");
    }

    let auth = ApiKeyAuth {
        id: row.id,
        principal: Principal {
            id: row.principal_id,
            issuer: row.issuer,
            subject: row.subject,
            display_name: row.display_name,
            is_operator: row.is_operator,
        },
        app_id: row.app_id,
        scopes,
        tpm_limit: row.tpm_limit,
        monthly_budget_micros: row.monthly_budget_micros,
        rpm_limit,
        rpm_remaining,
    };
    req.extensions_mut().insert(Some(auth));
    next.run(req).await
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn fail_audit_bucket_throttles_burst_and_refills_slowly() {
        let buckets = TokenBuckets::new(16, Duration::from_secs(60));
        let key_id = Uuid::new_v4();
        let t0 = Instant::now();
        for _ in 0..5 {
            assert!(buckets.take(key_id, 5, 5, t0).is_ok());
        }
        assert!(buckets.take(key_id, 5, 5, t0).is_err());
        assert!(buckets.take(key_id, 5, 5, t0 + Duration::from_secs(13)).is_ok());
    }

    #[test]
    fn parse_raw_token_rejects_legacy_prefix() {
        assert!(parse_raw_token("kgk_abcdefgh.secret_token_1234567890").is_none());
    }

    #[test]
    fn extract_gateway_token_rejects_operator_kko_prefix() {
        let op_tok = "kko_abcdefgh.secret_token_1234567890";
        assert!(parse_raw_token(op_tok).is_none());
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {op_tok}")).expect("hv"),
        );
        for surface in [
            GatewaySurface::OpenAi,
            GatewaySurface::Anthropic,
            GatewaySurface::Mcp,
        ] {
            assert_eq!(
                extract_gateway_token(&h, surface),
                Err("Invalid or missing API key.")
            );
        }
    }

    #[test]
    fn extract_gateway_token_enforces_anthropic_x_api_key_and_conflict_rules() {
        let tok1 = "kkp_abcdefgh.secret_token_1234567890";
        let tok2 = "kkp_ijklmnop.other_secret_token_9876";

        let mut h = HeaderMap::new();
        h.insert("x-api-key", HeaderValue::from_static(tok1));
        assert_eq!(
            extract_gateway_token(&h, GatewaySurface::Anthropic),
            Ok((tok1, "kkp_abcdefgh"))
        );
        assert!(extract_gateway_token(&h, GatewaySurface::OpenAi).is_err());
        assert!(extract_gateway_token(&h, GatewaySurface::Mcp).is_err());

        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {tok1}")).expect("hv"),
        );
        assert_eq!(
            extract_gateway_token(&h, GatewaySurface::Anthropic),
            Ok((tok1, "kkp_abcdefgh"))
        );

        let mut conflict = HeaderMap::new();
        conflict.insert("x-api-key", HeaderValue::from_static(tok1));
        conflict.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {tok2}")).expect("hv"),
        );
        assert_eq!(
            extract_gateway_token(&conflict, GatewaySurface::Anthropic),
            Err("Conflicting API key headers.")
        );

        let mut dup_x = HeaderMap::new();
        dup_x.append("x-api-key", HeaderValue::from_static(tok1));
        dup_x.append("x-api-key", HeaderValue::from_static(tok2));
        assert_eq!(
            extract_gateway_token(&dup_x, GatewaySurface::Anthropic),
            Err("Conflicting API key headers.")
        );
        assert_eq!(
            kernel::api_key::classify_path("/v1/messages/count_tokens"),
            Some(GatewaySurface::Anthropic)
        );
    }

    #[test]
    fn parse_api_key_scopes_rejects_empty_unknown_and_disallowed_entries() {
        assert_eq!(parse_api_key_scopes(&[]), None);
        assert_eq!(
            parse_api_key_scopes(&["model.generate".into(), "bogus.scope".into()]),
            None
        );
        assert_eq!(parse_api_key_scopes(&["model.decide".into()]), None);
        assert_eq!(
            parse_api_key_scopes(&["model.generate".into(), "model.decide".into()]),
            None
        );
        assert_eq!(
            parse_api_key_scopes(&["model.generate".into(), "mcp.call".into()]),
            Some(vec![Operation::ModelGenerate, Operation::McpCall])
        );
    }
}
