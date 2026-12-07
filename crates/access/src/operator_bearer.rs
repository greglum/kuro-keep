//! Operator bearer token (`kko_...`) authentication and strict route/scope allowlist
//! for the management origin (`/api/v1/me` and `/api/v1/admin/*`).

use axum::http::{HeaderMap, Method, header};
use kernel::{
    ApiError, Code, Kernel,
    context::{OperatorScope, Principal, RequestCtx, Session, SessionAuth, SessionKind},
    operator_token::parse_operator_token,
    sha256_hex,
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::session::constant_time_eq;

#[derive(sqlx::FromRow)]
struct TokenRow {
    id: Uuid,
    token_prefix: String,
    secret_hash: String,
    scopes: Vec<String>,
    expires_at: OffsetDateTime,
    last_used_stale: bool,
    principal_id: Uuid,
    issuer: String,
    subject: String,
    display_name: Option<String>,
    is_operator: bool,
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<(&str, &str)> {
    let mut vals = headers.get_all(header::AUTHORIZATION).iter();
    let raw = vals.next()?.to_str().ok()?;
    if vals.next().is_some() {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("bearer ") {
        return None;
    }
    parse_operator_token(trimmed[7..].trim())
}

fn decode_percent(seg: &str) -> Option<String> {
    let bytes = seg.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = (*bytes.get(i + 1)? as char).to_digit(16)?;
            let lo = (*bytes.get(i + 2)? as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn valid_param(seg: &str) -> bool {
    let Some(decoded) = decode_percent(seg) else {
        return false;
    };
    let b = decoded.as_bytes();
    if b.is_empty() || b.len() > 128 || decoded == "." || decoded == ".." || b[0] == b'.' {
        return false;
    }
    b.iter()
        .all(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_' || *c == b'.')
}

/// Explicit segment-based `(Method, Path)` route and scope allowlist for `kko_` tokens.
/// Runs before `next.run(req)` so `ManagementSession` handlers (such as release mutations)
/// are gated by scope even though they do not use the `Operator` extractor.
pub(crate) fn route_allowed(method: &Method, path: &str, scopes: &[OperatorScope]) -> bool {
    if scopes.is_empty() {
        return false;
    }
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.iter().any(|s| s.is_empty()) {
        return false;
    }

    if *method == Method::POST
        && matches!(
            segs.as_slice(),
            ["api", "v1", "admin", "operator-tokens", "revoke-self"]
        )
    {
        return true;
    }

    let has = |needed: OperatorScope| scopes.contains(&needed);

    match (method, segs.as_slice()) {
        (&Method::GET, ["api", "v1", "me"])
        | (&Method::GET, ["api", "v1", "admin", "overview"])
        | (&Method::GET, ["api", "v1", "admin", "requests"])
        | (&Method::GET, ["api", "v1", "admin", "operations"])
        | (&Method::GET, ["api", "v1", "admin", "usage"])
        | (&Method::GET, ["api", "v1", "admin", "usage", "breakdown"])
        | (&Method::GET, ["api", "v1", "admin", "apps"])
        | (&Method::GET, ["api", "v1", "admin", "resources"])
        | (&Method::GET, ["api", "v1", "admin", "connections"])
        | (&Method::GET, ["api", "v1", "admin", "routes"])
        | (&Method::GET, ["api", "v1", "admin", "prompts"])
        | (&Method::GET, ["api", "v1", "admin", "api-keys"])
        | (&Method::GET, ["api", "v1", "admin", "guardrails"])
        | (&Method::GET, ["api", "v1", "admin", "guardrails", "locks"])
        | (&Method::GET, ["api", "v1", "admin", "mcp-upstreams"])
        | (&Method::GET, ["api", "v1", "admin", "audit"])
        | (&Method::GET, ["api", "v1", "admin", "openapi.json"]) => has(OperatorScope::AdminRead),

        (&Method::GET, ["api", "v1", "admin", "budgets", app])
        | (&Method::GET, ["api", "v1", "admin", "requests", app]) => {
            valid_param(app) && has(OperatorScope::AdminRead)
        }

        (&Method::GET, ["api", "v1", "admin", "apps", app, "releases"]) => {
            valid_param(app) && (has(OperatorScope::AdminRead) || has(OperatorScope::ReleasesPublish))
        }

        (&Method::GET, ["api", "v1", "admin", "metrics"]) => has(OperatorScope::MetricsScrape),

        (&Method::POST, ["api", "v1", "admin", "apps", app, "releases"])
        | (&Method::POST, ["api", "v1", "admin", "apps", app, "activate"]) => {
            valid_param(app) && has(OperatorScope::ReleasesPublish)
        }

        (&Method::POST, ["api", "v1", "admin", "apps", app, "releases", release, "retire"]) => {
            valid_param(app) && valid_param(release) && has(OperatorScope::ReleasesPublish)
        }

        (&Method::POST, ["api", "v1", "admin", "operations", id, "reconcile"])
        | (&Method::POST, ["api", "v1", "admin", "connections", id, "test"])
        | (&Method::DELETE, ["api", "v1", "admin", "guardrails", "locks", id])
        | (&Method::POST, ["api", "v1", "admin", "api-keys", id, "revoke"]) => {
            valid_param(id) && has(OperatorScope::AdminOps)
        }

        _ => false,
    }
}

pub(crate) async fn authenticate(
    kernel: &Kernel,
    ctx: &RequestCtx,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Result<Session, ApiError> {
    let Some((raw_token, prefix)) = extract_bearer_token(headers) else {
        return Err(ApiError::with_message(Code::Unauthenticated, "Invalid operator token.").request(ctx.id));
    };
    let candidate_hash = sha256_hex(raw_token);
    let row: Option<TokenRow> = sqlx::query_as(
        "SELECT t.id, t.token_prefix, t.secret_hash, t.scopes, t.expires_at,
                (t.last_used_at IS NULL OR t.last_used_at < now() - interval '60 seconds') AS last_used_stale,
                p.id AS principal_id, p.issuer, p.subject, p.display_name, p.is_operator
           FROM operator_tokens t
           JOIN principals p ON p.id = t.principal_id
          WHERE t.token_prefix = $1
            AND t.revoked_at IS NULL
            AND t.expires_at > now()
            AND p.is_operator = true
            AND p.disabled_at IS NULL",
    )
    .bind(prefix)
    .fetch_optional(&kernel.db)
    .await?;

    let Some(row) = row else {
        return Err(
            ApiError::with_message(Code::Unauthenticated, "Invalid or expired operator token.")
                .request(ctx.id),
        );
    };
    if !constant_time_eq(candidate_hash.as_bytes(), row.secret_hash.as_bytes()) {
        return Err(
            ApiError::with_message(Code::Unauthenticated, "Invalid or expired operator token.")
                .request(ctx.id),
        );
    }

    let mut scopes = Vec::with_capacity(row.scopes.len());
    for raw_scope in &row.scopes {
        let Some(parsed) = OperatorScope::parse(raw_scope) else {
            return Err(
                ApiError::with_message(Code::Unauthenticated, "Invalid operator token scope.")
                    .request(ctx.id),
            );
        };
        scopes.push(parsed);
    }
    if scopes.is_empty() {
        return Err(
            ApiError::with_message(Code::Unauthenticated, "Invalid operator token scope.").request(ctx.id),
        );
    }

    if row.last_used_stale
        && let Err(e) = sqlx::query("UPDATE operator_tokens SET last_used_at = now() WHERE id = $1")
            .bind(row.id)
            .execute(&kernel.db)
            .await
    {
        tracing::warn!(error = %e, "operator_token last_used_at update failed");
    }

    if !route_allowed(method, path, &scopes) {
        return Err(
            ApiError::with_message(Code::Forbidden, "Operator token does not allow this route.")
                .request(ctx.id),
        );
    }

    Ok(Session {
        id: row.id,
        principal: Principal {
            id: row.principal_id,
            issuer: row.issuer,
            subject: row.subject,
            display_name: row.display_name,
            is_operator: row.is_operator,
        },
        kind: SessionKind::Management,
        app_id: None,
        host: ctx.origin.host.clone(),
        csrf_token: String::new(),
        auth: SessionAuth::OperatorToken {
            token_id: row.id,
            token_prefix: row.token_prefix,
            scopes,
            expires_at: row.expires_at,
        },
    })
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use kernel::context::OperatorScope;

    use super::route_allowed;

    #[test]
    fn route_allowed_enforces_exact_segments_and_scopes() {
        assert!(route_allowed(
            &Method::GET,
            "/api/v1/me",
            &[OperatorScope::AdminRead]
        ));
        assert!(route_allowed(
            &Method::GET,
            "/api/v1/admin/budgets/app1",
            &[OperatorScope::AdminRead]
        ));
        assert!(!route_allowed(
            &Method::GET,
            "/api/v1/admin/budgets/..",
            &[OperatorScope::AdminRead]
        ));
        assert!(!route_allowed(
            &Method::GET,
            "/api/v1/admin/budgets/.",
            &[OperatorScope::AdminRead]
        ));
        assert!(!route_allowed(
            &Method::GET,
            "/api/v1/admin/budgets/",
            &[OperatorScope::AdminRead]
        ));
        assert!(!route_allowed(
            &Method::GET,
            "/api/v1/admin/budgets/%2e%2e",
            &[OperatorScope::AdminRead]
        ));
        assert!(!route_allowed(
            &Method::POST,
            "/api/v1/admin/operator-tokens",
            &OperatorScope::ALL
        ));
        assert!(route_allowed(
            &Method::POST,
            "/api/v1/admin/operator-tokens/revoke-self",
            &[OperatorScope::MetricsScrape]
        ));
        assert!(route_allowed(
            &Method::DELETE,
            "/api/v1/admin/guardrails/locks/lock-1",
            &[OperatorScope::AdminOps]
        ));
        assert!(!route_allowed(
            &Method::DELETE,
            "/api/v1/admin/guardrails/locks/lock-1",
            &[OperatorScope::AdminRead]
        ));
        assert!(route_allowed(
            &Method::GET,
            "/api/v1/admin/overview",
            &[OperatorScope::AdminRead]
        ));
        assert!(route_allowed(
            &Method::GET,
            "/api/v1/admin/requests/req-1",
            &[OperatorScope::AdminRead]
        ));
        assert!(!route_allowed(
            &Method::GET,
            "/api/v1/admin/requests/..",
            &[OperatorScope::AdminRead]
        ));
        assert!(route_allowed(
            &Method::POST,
            "/api/v1/admin/connections/conn-1/test",
            &[OperatorScope::AdminOps]
        ));
        assert!(!route_allowed(
            &Method::POST,
            "/api/v1/admin/connections/conn-1/test",
            &[OperatorScope::AdminRead]
        ));
        assert!(!route_allowed(
            &Method::POST,
            "/api/v1/admin/connections/..%2fbad/test",
            &[OperatorScope::AdminOps]
        ));
        for bad in [
            "/api/v1/admin/budgets/%2e.",
            "/api/v1/admin/budgets/.%2e",
            "/api/v1/admin/budgets/%252e%252e",
            "/api/v1/admin/budgets/id%00",
            "/api/v1/admin/budgets/id%0a",
            "/api/v1/admin/budgets/%zz",
        ] {
            assert!(
                !route_allowed(&Method::GET, bad, &[OperatorScope::AdminRead]),
                "expected rejection for {bad}"
            );
        }
        assert!(route_allowed(
            &Method::POST,
            "/api/v1/admin/apps/app1/releases/v1.0.2/retire",
            &[OperatorScope::ReleasesPublish]
        ));
    }
}
