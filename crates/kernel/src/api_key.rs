//! Virtual API key context, shared gateway path classification, and protocol-native error
//! envelopes for `/v1/*` (OpenAI / Anthropic) and `/mcp` (JSON-RPC 2.0).

use axum::{
    Json,
    extract::FromRequestParts,
    http::{HeaderMap, StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use serde_json::json;
use uuid::Uuid;

use crate::{
    authz::Operation,
    context::Principal,
    error::{ApiError, Code},
};

/// Gateway protocol surface for API key authentication and wire error formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewaySurface {
    /// OpenAI-compatible HTTP endpoints under `/v1/*`.
    OpenAi,
    /// Anthropic Messages HTTP endpoint at `/v1/messages`.
    Anthropic,
    /// Model Context Protocol JSON-RPC endpoint at `/mcp`.
    Mcp,
}

/// Classify a request path into a gateway surface, if any.
pub fn classify_path(path: &str) -> Option<GatewaySurface> {
    if path == "/v1/messages" || path.starts_with("/v1/messages/") {
        Some(GatewaySurface::Anthropic)
    } else if path.starts_with("/v1/") {
        Some(GatewaySurface::OpenAi)
    } else if path == "/mcp" {
        Some(GatewaySurface::Mcp)
    } else {
        None
    }
}

/// MCP revisions that negotiate with `initialize`. A legacy client that negotiated down sends
/// `MCP-Protocol-Version: 2025-03-26`, so a header naming one of these is not a modern marker.
pub const MCP_HANDSHAKE_REVISIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// True when the HTTP headers alone mark an MCP request as per-request (`2026-07-28`) era: a
/// mirrored `Mcp-Method` or `Mcp-Name`, or an `MCP-Protocol-Version` that is not a handshake
/// revision. Middleware uses this before the body is read; the handler also checks `_meta`.
pub fn mcp_modern_headers(headers: &HeaderMap) -> bool {
    headers.contains_key("mcp-method")
        || headers.contains_key("mcp-name")
        || headers
            .get_all("mcp-protocol-version")
            .iter()
            .any(|v| v.to_str().map_or(true, |s| !MCP_HANDSHAKE_REVISIONS.contains(&s)))
}

/// Format a gateway refusal in the surface's wire protocol while preserving its HTTP status.
/// `mcp_modern` ([`mcp_modern_headers`]) drops the unknown `id` from an MCP body: `2026-07-28`
/// allows a string or integer id or none, never `null`. Legacy MCP keeps `id: null`. A modern
/// MCP `403` has an empty body, because `2026-07-28` forbids the `-32002` code legacy uses there
/// and its transport permits an empty `403`.
pub fn gateway_error_response(
    surface: GatewaySurface,
    mcp_modern: bool,
    status: StatusCode,
    err_type: &str,
    code: &str,
    message: &str,
) -> Response {
    if surface == GatewaySurface::Mcp && mcp_modern && status == StatusCode::FORBIDDEN {
        return status.into_response();
    }
    let body = match surface {
        GatewaySurface::OpenAi => json!({
            "error": {
                "message": message,
                "type": err_type,
                "param": null,
                "code": code,
            }
        }),
        GatewaySurface::Anthropic => {
            let anthropic_type = match status {
                StatusCode::UNAUTHORIZED => "authentication_error",
                StatusCode::FORBIDDEN => "permission_error",
                StatusCode::NOT_FOUND => "not_found_error",
                StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
                StatusCode::BAD_REQUEST
                | StatusCode::CONFLICT
                | StatusCode::PAYLOAD_TOO_LARGE
                | StatusCode::UNPROCESSABLE_ENTITY => "invalid_request_error",
                StatusCode::REQUEST_TIMEOUT => "timeout_error",
                StatusCode::SERVICE_UNAVAILABLE => "overloaded_error",
                _ => "api_error",
            };
            json!({
                "type": "error",
                "error": {
                    "type": anthropic_type,
                    "message": message,
                }
            })
        }
        GatewaySurface::Mcp => {
            let rpc_code: i64 = match status {
                StatusCode::UNAUTHORIZED => -32001,
                StatusCode::FORBIDDEN => -32002,
                StatusCode::TOO_MANY_REQUESTS => -32003,
                StatusCode::NOT_FOUND => -32601,
                _ => -32603,
            };
            let mut body = json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": rpc_code,
                    "message": message,
                    "data": { "code": code },
                }
            });
            if mcp_modern && let Some(obj) = body.as_object_mut() {
                obj.remove("id");
            }
            body
        }
    };
    (status, Json(body)).into_response()
}

/// Authenticated virtual API key bound to a principal and an app.
#[derive(Debug, Clone)]
pub struct ApiKeyAuth {
    pub id: Uuid,
    pub principal: Principal,
    pub app_id: String,
    pub scopes: Vec<Operation>,
    pub tpm_limit: Option<i32>,
    pub monthly_budget_micros: Option<i64>,
}

impl ApiKeyAuth {
    /// True only when the key explicitly includes `op` (fail closed on empty scopes).
    pub fn allows(&self, op: Operation) -> bool {
        self.scopes.contains(&op)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ApiKeyAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Option<ApiKeyAuth>>()
            .cloned()
            .flatten()
            .ok_or_else(|| ApiError::new(Code::Unauthenticated))
    }
}

#[cfg(test)]
mod wire_error_tests {
    use axum::{body::to_bytes, http::StatusCode};
    use serde_json::Value;

    use super::{GatewaySurface, gateway_error_response};
    use crate::error::Code;

    // Compile-time guard: fails if a new `Code` variant is added without updating `Code::ALL`.
    fn code_index(code: Code) -> usize {
        match code {
            Code::Unauthenticated => 0,
            Code::Forbidden => 1,
            Code::AppContextMismatch => 2,
            Code::CsrfFailed => 3,
            Code::NotFound => 4,
            Code::UnknownOrigin => 5,
            Code::ValidationFailed => 6,
            Code::UnsupportedCapability => 7,
            Code::UnsupportedOption => 8,
            Code::Conflict => 9,
            Code::IdempotencyConflict => 10,
            Code::KeyExpired => 11,
            Code::AllowanceExhausted => 12,
            Code::Overloaded => 13,
            Code::StoragePressure => 14,
            Code::EgressBudgetExhausted => 15,
            Code::UpstreamFailed => 16,
            Code::DecisionInvalid => 17,
            Code::Unavailable => 18,
            Code::Internal => 19,
        }
    }

    #[tokio::test]
    async fn gateway_error_response_formats_every_code_on_every_surface() {
        assert_eq!(Code::ALL.len(), 20);
        for (idx, code) in Code::ALL.into_iter().enumerate() {
            assert_eq!(code_index(code), idx, "{code:?} position in Code::ALL");
            let status = code.status();
            let safe_msg = "Request refused.";

            // OpenAI middleware envelope.
            let resp = gateway_error_response(
                GatewaySurface::OpenAi,
                false,
                status,
                "invalid_request_error",
                code.as_str(),
                safe_msg,
            );
            assert_eq!(resp.status(), status);
            let body: Value =
                serde_json::from_slice(&to_bytes(resp.into_body(), 16 * 1024).await.expect("openai body"))
                    .expect("openai json");
            assert_eq!(body["error"]["code"], code.as_str());
            assert_eq!(body["error"]["message"], safe_msg);

            // Anthropic middleware envelope.
            let resp = gateway_error_response(
                GatewaySurface::Anthropic,
                false,
                status,
                "invalid_request_error",
                code.as_str(),
                safe_msg,
            );
            assert_eq!(resp.status(), status);
            let body: Value = serde_json::from_slice(
                &to_bytes(resp.into_body(), 16 * 1024)
                    .await
                    .expect("anthropic body"),
            )
            .expect("anthropic json");
            assert_eq!(body["type"], "error");
            assert!(body["error"]["type"].is_string());
            assert_eq!(body["error"]["message"], safe_msg);

            // Legacy MCP keeps `id: null`.
            let resp = gateway_error_response(
                GatewaySurface::Mcp,
                false,
                status,
                "invalid_request_error",
                code.as_str(),
                safe_msg,
            );
            assert_eq!(resp.status(), status);
            let body: Value = serde_json::from_slice(
                &to_bytes(resp.into_body(), 16 * 1024)
                    .await
                    .expect("legacy mcp body"),
            )
            .expect("legacy mcp json");
            assert_eq!(body["jsonrpc"], "2.0");
            assert!(body.get("id").is_some_and(Value::is_null));
            assert!(body["error"]["code"].is_i64());

            // Modern MCP omits `id`, uses empty body for 403, and never emits `-32002`.
            let resp = gateway_error_response(
                GatewaySurface::Mcp,
                true,
                status,
                "invalid_request_error",
                code.as_str(),
                safe_msg,
            );
            assert_eq!(resp.status(), status);
            let bytes = to_bytes(resp.into_body(), 16 * 1024)
                .await
                .expect("modern mcp body");
            if status == StatusCode::FORBIDDEN {
                assert!(bytes.is_empty(), "modern MCP 403 must be empty for {code:?}");
            } else {
                let body: Value = serde_json::from_slice(&bytes).expect("modern mcp json");
                assert_eq!(body["jsonrpc"], "2.0");
                assert!(body.get("id").is_none(), "modern MCP must omit id for {code:?}");
                assert_ne!(body["error"]["code"].as_i64(), Some(-32002), "{code:?}");
            }
        }
    }
}
