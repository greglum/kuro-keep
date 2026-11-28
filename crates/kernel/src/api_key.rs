//! Virtual API key context, shared gateway path classification, and protocol-native error
//! envelopes for `/v1/*` (OpenAI) and `/mcp` (JSON-RPC 2.0).

use axum::{
    Json,
    extract::FromRequestParts,
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use serde_json::json;
use uuid::Uuid;

use crate::{
    authz::Operation,
    context::Principal,
    error::{ApiError, Code},
};

/// Bearer-authenticated gateway protocol surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewaySurface {
    /// OpenAI-compatible HTTP endpoints under `/v1/*`.
    OpenAi,
    /// Model Context Protocol JSON-RPC endpoint at `/mcp`.
    Mcp,
}

/// Classify a request path into a bearer-authenticated gateway surface, if any.
pub fn classify_path(path: &str) -> Option<GatewaySurface> {
    if path.starts_with("/v1/") {
        Some(GatewaySurface::OpenAi)
    } else if path == "/mcp" {
        Some(GatewaySurface::Mcp)
    } else {
        None
    }
}

/// Format a gateway refusal in the surface's wire protocol while preserving its HTTP status.
pub fn gateway_error_response(
    surface: GatewaySurface,
    status: StatusCode,
    err_type: &str,
    code: &str,
    message: &str,
) -> Response {
    let body = match surface {
        GatewaySurface::OpenAi => json!({
            "error": {
                "message": message,
                "type": err_type,
                "param": null,
                "code": code,
            }
        }),
        GatewaySurface::Mcp => {
            let rpc_code: i64 = match status {
                StatusCode::UNAUTHORIZED => -32001,
                StatusCode::FORBIDDEN => -32002,
                StatusCode::TOO_MANY_REQUESTS => -32003,
                StatusCode::NOT_FOUND => -32601,
                _ => -32603,
            };
            json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": rpc_code,
                    "message": message,
                    "data": { "code": code },
                }
            })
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
