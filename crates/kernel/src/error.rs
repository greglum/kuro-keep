//! Stable, safe API errors. Internal causes are logged by request id, never returned.
//!
//! `context::resolve_origin` runs each request inside a `REQUEST_ID` scope, so an error built
//! anywhere in the request's own task carries its id without explicit stamping. Work spawned onto
//! another task must hand its error back to the request task, or stamp it with `request`.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    Unauthenticated,
    Forbidden,
    AppContextMismatch,
    CsrfFailed,
    NotFound,
    UnknownOrigin,
    ValidationFailed,
    UnsupportedCapability,
    Conflict,
    IdempotencyConflict,
    KeyExpired,
    AllowanceExhausted,
    Overloaded,
    StoragePressure,
    EgressBudgetExhausted,
    UpstreamFailed,
    /// A decision model's output did not match the resource's output contract. The call was
    /// still charged.
    DecisionInvalid,
    Unavailable,
    Internal,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unauthenticated => "unauthenticated",
            Self::Forbidden => "forbidden",
            Self::AppContextMismatch => "app_context_mismatch",
            Self::CsrfFailed => "csrf_failed",
            Self::NotFound => "not_found",
            Self::UnknownOrigin => "unknown_origin",
            Self::ValidationFailed => "validation_failed",
            Self::UnsupportedCapability => "unsupported_capability",
            Self::Conflict => "conflict",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::KeyExpired => "key_expired",
            Self::AllowanceExhausted => "allowance_exhausted",
            Self::Overloaded => "overloaded",
            Self::StoragePressure => "storage_pressure",
            Self::EgressBudgetExhausted => "egress_budget_exhausted",
            Self::UpstreamFailed => "upstream_failed",
            Self::DecisionInvalid => "decision_invalid",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }

    pub fn status(self) -> StatusCode {
        match self {
            Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::Forbidden | Self::AppContextMismatch | Self::CsrfFailed => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::UnknownOrigin => StatusCode::MISDIRECTED_REQUEST,
            Self::ValidationFailed
            | Self::UnsupportedCapability
            | Self::KeyExpired
            | Self::DecisionInvalid => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Conflict | Self::IdempotencyConflict => StatusCode::CONFLICT,
            Self::AllowanceExhausted => StatusCode::TOO_MANY_REQUESTS,
            Self::Overloaded | Self::StoragePressure | Self::EgressBudgetExhausted | Self::Unavailable => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::UpstreamFailed => StatusCode::BAD_GATEWAY,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn default_message(self) -> &'static str {
        match self {
            Self::Unauthenticated => "Sign in to continue.",
            Self::Forbidden => "You do not have access to this operation.",
            Self::AppContextMismatch => "The request does not match this app.",
            Self::CsrfFailed => "The request could not be verified.",
            Self::NotFound => "Not found.",
            Self::UnknownOrigin => "This host is not configured.",
            Self::ValidationFailed => "The request is invalid.",
            Self::UnsupportedCapability => "This resource does not support that operation.",
            Self::Conflict => "The resource changed. Reload and try again.",
            Self::IdempotencyConflict => "That operation key was already used.",
            Self::KeyExpired => "The operation key is outside its valid window.",
            Self::AllowanceExhausted => "The app's allowance for this period is used up.",
            Self::Overloaded => "The service is busy. Try again later.",
            Self::StoragePressure => "The service is low on storage and is refusing new work.",
            Self::EgressBudgetExhausted => "This site has reached its transfer budget for the month.",
            Self::UpstreamFailed => "An upstream resource failed.",
            Self::DecisionInvalid => "The model's answer did not match the decision's output contract.",
            Self::Unavailable => "The service is unavailable.",
            Self::Internal => "Something went wrong.",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub code: Code,
    /// Safe, user-facing detail. Never SQL, provider bodies, secrets or traces.
    pub message: Option<String>,
    pub request_id: Option<Uuid>,
}

pub type ApiResult<T> = Result<T, ApiError>;

tokio::task_local! {
    /// The current request's id; set by `context::resolve_origin` for the request's task.
    pub static REQUEST_ID: Uuid;
}

fn current_request_id() -> Option<Uuid> {
    REQUEST_ID.try_with(|id| *id).ok()
}

impl ApiError {
    pub fn new(code: Code) -> Self {
        Self {
            code,
            message: None,
            request_id: None,
        }
    }

    pub fn with_message(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: Some(message.into()),
            request_id: None,
        }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::with_message(Code::ValidationFailed, message)
    }

    /// Log the cause by request id and return a generic internal error.
    pub fn internal(cause: impl std::fmt::Display) -> Self {
        tracing::error!(error = %cause, request_id = ?current_request_id(), "internal error");
        Self::new(Code::Internal)
    }

    /// Stamp an explicit id, for errors rendered outside the request's `REQUEST_ID` scope.
    pub fn request(mut self, id: Uuid) -> Self {
        self.request_id = Some(id);
        self
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        match e {
            sqlx::Error::RowNotFound => Self::new(Code::NotFound),
            sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed => {
                tracing::warn!(error = %e, "database unavailable");
                Self::new(Code::Unavailable)
            }
            other => Self::internal(other),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "error": {
                "code": self.code.as_str(),
                "message": self.message.as_deref().unwrap_or(self.code.default_message()),
                "request_id": self.request_id.or_else(current_request_id),
            }
        });
        let mut response = (self.code.status(), Json(body)).into_response();
        response
            .headers_mut()
            .insert("cache-control", axum::http::HeaderValue::from_static("no-store"));
        response
    }
}
