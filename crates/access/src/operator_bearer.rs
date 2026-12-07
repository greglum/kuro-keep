//! Operator bearer token (`kko_...`) authentication and strict route/scope allowlist
//! for the management origin (`/api/v1/me` and `/api/v1/admin/*`).

use std::time::Instant;

use axum::http::{HeaderMap, Method, header};
use kernel::{
    ApiError, Code, audit,
    context::{OperatorScope, Principal, RequestCtx, Session, SessionAuth, SessionKind},
    operator_token::{parse_operator_token, strip_bearer},
    sha256_hex,
};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::session::{SessionState, constant_time_eq};

#[derive(sqlx::FromRow)]
struct TokenRow {
    id: Uuid,
    token_prefix: String,
    secret_hash: String,
    scopes: Vec<String>,
    expires_at: OffsetDateTime,
    revoked_at: Option<OffsetDateTime>,
    last_used_stale: bool,
    principal_id: Uuid,
    issuer: String,
    subject: String,
    display_name: Option<String>,
    is_operator: bool,
    principal_disabled: bool,
}

async fn record_auth_failure(state: &SessionState, row: &TokenRow, request_id: Uuid, reason: &str) {
    if state.auth_fail_audit.take(row.id, 5, 5, Instant::now()).is_err() {
        tracing::warn!(
            token_prefix = %row.token_prefix,
            reason,
            "throttled operator_token.auth failure audit write"
        );
        return;
    }
    audit::refused(
        &state.kernel.db,
        row.principal_id,
        request_id,
        "operator_token.auth",
        ("operator_token", &row.token_prefix),
        json!({ "reason": reason }),
    )
    .await;
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<(&str, &str)> {
    let mut vals = headers.get_all(header::AUTHORIZATION).iter();
    let raw = vals.next()?.to_str().ok()?;
    if vals.next().is_some() {
        return None;
    }
    strip_bearer(raw).and_then(parse_operator_token)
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

/// One route pattern and the operator scopes accepted on it (`&[]` accepts any valid scope).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteRule {
    pub method: &'static str,
    pub template: &'static str,
    pub any_scope: &'static [OperatorScope],
}

const READ: &[OperatorScope] = &[OperatorScope::AdminRead];
const METRICS: &[OperatorScope] = &[OperatorScope::MetricsScrape];
const RELEASES: &[OperatorScope] = &[OperatorScope::ReleasesPublish];
const READ_OR_RELEASES: &[OperatorScope] = &[OperatorScope::AdminRead, OperatorScope::ReleasesPublish];
const OPS: &[OperatorScope] = &[OperatorScope::AdminOps];

/// Canonical operator bearer route and scope allowlist shared by enforcement and contract tests.
pub const ROUTE_RULES: &[RouteRule] = &[
    RouteRule {
        method: "POST",
        template: "/api/v1/admin/operator-tokens/revoke-self",
        any_scope: &[],
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/me",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/overview",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/requests",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/operations",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/usage",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/usage/breakdown",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/apps",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/resources",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/connections",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/routes",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/prompts",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/api-keys",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/guardrails",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/guardrails/locks",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/mcp-upstreams",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/audit",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/openapi.json",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/budgets/{app}",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/requests/{id}",
        any_scope: READ,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/apps/{app}/releases",
        any_scope: READ_OR_RELEASES,
    },
    RouteRule {
        method: "GET",
        template: "/api/v1/admin/metrics",
        any_scope: METRICS,
    },
    RouteRule {
        method: "POST",
        template: "/api/v1/admin/apps/{app}/releases",
        any_scope: RELEASES,
    },
    RouteRule {
        method: "POST",
        template: "/api/v1/admin/apps/{app}/activate",
        any_scope: RELEASES,
    },
    RouteRule {
        method: "POST",
        template: "/api/v1/admin/apps/{app}/releases/{release}/retire",
        any_scope: RELEASES,
    },
    RouteRule {
        method: "POST",
        template: "/api/v1/admin/operations/{id}/reconcile",
        any_scope: OPS,
    },
    RouteRule {
        method: "POST",
        template: "/api/v1/admin/connections/{id}/test",
        any_scope: OPS,
    },
    RouteRule {
        method: "DELETE",
        template: "/api/v1/admin/guardrails/locks/{id}",
        any_scope: OPS,
    },
    RouteRule {
        method: "POST",
        template: "/api/v1/admin/api-keys/{id}/revoke",
        any_scope: OPS,
    },
];

fn matches_template(template: &str, segs: &[&str]) -> bool {
    let mut tpl_iter = template.trim_start_matches('/').split('/');
    for &seg in segs {
        let Some(pat) = tpl_iter.next() else {
            return false;
        };
        if pat.starts_with('{') && pat.ends_with('}') {
            if !valid_param(seg) {
                return false;
            }
        } else if pat != seg {
            return false;
        }
    }
    tpl_iter.next().is_none()
}

/// Explicit segment-based `(Method, Path)` route and scope allowlist for `kko_` tokens.
/// Runs before `next.run(req)` so `ManagementSession` handlers (such as release mutations)
/// are gated by scope even though they do not use the `Operator` extractor.
pub fn route_allowed(method: &Method, path: &str, scopes: &[OperatorScope]) -> bool {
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

    ROUTE_RULES.iter().any(|rule| {
        rule.method == method.as_str()
            && matches_template(rule.template, &segs)
            && (rule.any_scope.is_empty() || rule.any_scope.iter().any(|needed| scopes.contains(needed)))
    })
}

pub(crate) async fn authenticate(
    state: &SessionState,
    ctx: &RequestCtx,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Result<Session, ApiError> {
    if state.bearer_failures.is_limited(ctx) {
        return Err(ApiError::with_message(
            Code::Overloaded,
            "Too many failed operator token attempts. Try again shortly.",
        )
        .request(ctx.id));
    }
    let Some((raw_token, prefix)) = extract_bearer_token(headers) else {
        state.bearer_failures.record_failure(ctx);
        return Err(ApiError::with_message(Code::Unauthenticated, "Invalid operator token.").request(ctx.id));
    };
    let candidate_hash = sha256_hex(raw_token);
    let row: Option<TokenRow> = sqlx::query_as(
        "SELECT t.id, t.token_prefix, t.secret_hash, t.scopes, t.expires_at, t.revoked_at,
                (t.last_used_at IS NULL OR t.last_used_at < now() - interval '60 seconds') AS last_used_stale,
                p.id AS principal_id, p.issuer, p.subject, p.display_name, p.is_operator,
                p.disabled_at IS NOT NULL AS principal_disabled
           FROM operator_tokens t
           JOIN principals p ON p.id = t.principal_id
          WHERE t.token_prefix = $1",
    )
    .bind(prefix)
    .fetch_optional(&state.kernel.db)
    .await?;

    let Some(row) = row else {
        state.bearer_failures.record_failure(ctx);
        return Err(
            ApiError::with_message(Code::Unauthenticated, "Invalid or expired operator token.")
                .request(ctx.id),
        );
    };
    let fail_reason = if !constant_time_eq(candidate_hash.as_bytes(), row.secret_hash.as_bytes()) {
        Some("bad_secret")
    } else if row.revoked_at.is_some() {
        Some("revoked")
    } else if row.expires_at <= OffsetDateTime::now_utc() {
        Some("expired")
    } else if row.principal_disabled {
        Some("principal_disabled")
    } else if !row.is_operator {
        Some("not_operator")
    } else {
        None
    };
    if let Some(reason) = fail_reason {
        state.bearer_failures.record_failure(ctx);
        record_auth_failure(state, &row, ctx.id, reason).await;
        return Err(
            ApiError::with_message(Code::Unauthenticated, "Invalid or expired operator token.")
                .request(ctx.id),
        );
    }

    let mut scopes = Vec::with_capacity(row.scopes.len());
    for raw_scope in &row.scopes {
        let Some(parsed) = OperatorScope::parse(raw_scope) else {
            state.bearer_failures.record_failure(ctx);
            record_auth_failure(state, &row, ctx.id, "invalid_scope").await;
            return Err(
                ApiError::with_message(Code::Unauthenticated, "Invalid operator token scope.")
                    .request(ctx.id),
            );
        };
        scopes.push(parsed);
    }
    if scopes.is_empty() {
        state.bearer_failures.record_failure(ctx);
        record_auth_failure(state, &row, ctx.id, "invalid_scope").await;
        return Err(
            ApiError::with_message(Code::Unauthenticated, "Invalid operator token scope.").request(ctx.id),
        );
    }

    if !route_allowed(method, path, &scopes) {
        return Err(
            ApiError::with_message(Code::Forbidden, "Operator token does not allow this route.")
                .request(ctx.id),
        );
    }

    if row.last_used_stale
        && let Err(e) = sqlx::query("UPDATE operator_tokens SET last_used_at = now() WHERE id = $1")
            .bind(row.id)
            .execute(&state.kernel.db)
            .await
    {
        tracing::warn!(error = %e, "operator_token last_used_at update failed");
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
