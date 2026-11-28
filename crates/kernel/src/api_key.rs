//! Virtual API key context attached by `access::api_key_layer` for `/v1/*` gateway routes.

use axum::{extract::FromRequestParts, http::request::Parts};

use uuid::Uuid;

use crate::{
    authz::Operation,
    context::Principal,
    error::{ApiError, Code},
};

/// Authenticated virtual API key bound to a principal and an app.
#[derive(Debug, Clone)]
pub struct ApiKeyAuth {
    pub id: Uuid,
    pub key_prefix: String,
    pub name: String,
    pub principal: Principal,
    pub app_id: String,
    pub scopes: Vec<Operation>,
    pub rpm_limit: Option<i32>,
    pub monthly_budget_micros: Option<i64>,
}

impl ApiKeyAuth {
    /// True when the key permits `op` (an empty scope list permits all supported operations).
    pub fn allows(&self, op: Operation) -> bool {
        self.scopes.is_empty() || self.scopes.contains(&op)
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
