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
    /// A request option this resource's capability set does not include (`field` names it).
    /// Refused, never dropped.
    UnsupportedOption,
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
    /// Every stable error code, in declaration order.
    pub const ALL: [Self; 20] = [
        Self::Unauthenticated,
        Self::Forbidden,
        Self::AppContextMismatch,
        Self::CsrfFailed,
        Self::NotFound,
        Self::UnknownOrigin,
        Self::ValidationFailed,
        Self::UnsupportedCapability,
        Self::UnsupportedOption,
        Self::Conflict,
        Self::IdempotencyConflict,
        Self::KeyExpired,
        Self::AllowanceExhausted,
        Self::Overloaded,
        Self::StoragePressure,
        Self::EgressBudgetExhausted,
        Self::UpstreamFailed,
        Self::DecisionInvalid,
        Self::Unavailable,
        Self::Internal,
    ];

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
            Self::UnsupportedOption => "unsupported_option",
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
            | Self::UnsupportedOption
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
            Self::UnsupportedOption => "This resource does not accept that option.",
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
    /// JSON pointer (RFC 6901) to the request body field at fault. Absent for headers and path
    /// parts; `fix` names those.
    pub field: Option<String>,
    /// One short sentence of what to do. Fixed text: never secrets, SQL values or model text.
    pub fix: Option<String>,
    /// Optional `Retry-After` seconds for rate-limited or throttled responses.
    pub retry_after_secs: Option<u64>,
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
            field: None,
            fix: None,
            retry_after_secs: None,
        }
    }

    pub fn with_message(code: Code, message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
            ..Self::new(code)
        }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::with_message(Code::ValidationFailed, message)
    }

    /// Log the cause by request id and trace context and return a generic internal error.
    pub fn internal(cause: impl std::fmt::Display) -> Self {
        let request_id = current_request_id().map(|id| id.to_string());
        let trace_id = crate::trace_context::current_trace_id_hex();
        let span_id = crate::trace_context::current_span_id_hex();
        tracing::error!(
            error = %cause,
            request_id = request_id.as_deref(),
            trace_id = trace_id.as_deref(),
            span_id = span_id.as_deref(),
            "internal error"
        );
        Self::new(Code::Internal)
    }

    /// A request option outside the resource's capability set, at JSON pointer `field`.
    pub fn unsupported_option(field: impl Into<String>, fix: impl Into<String>) -> Self {
        Self::new(Code::UnsupportedOption).field(field).fix(fix)
    }

    /// Point at the request body field at fault (a JSON pointer such as `/max_tokens`).
    pub fn field(mut self, pointer: impl Into<String>) -> Self {
        self.field = Some(pointer.into());
        self
    }

    /// One short, fixed sentence of what the caller should do.
    pub fn fix(mut self, text: impl Into<String>) -> Self {
        self.fix = Some(text.into());
        self
    }

    /// Stamp an explicit id, for errors rendered outside the request's `REQUEST_ID` scope.
    pub fn request(mut self, id: Uuid) -> Self {
        self.request_id = Some(id);
        self
    }

    /// Attach a `Retry-After` header (in seconds) when the response is rendered.
    pub fn retry_after(mut self, secs: u64) -> Self {
        self.retry_after_secs = Some(secs.max(1));
        self
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        match e {
            sqlx::Error::RowNotFound => Self::new(Code::NotFound),
            sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed => {
                let request_id = current_request_id().map(|id| id.to_string());
                let trace_id = crate::trace_context::current_trace_id_hex();
                let span_id = crate::trace_context::current_span_id_hex();
                tracing::warn!(
                    error = %e,
                    request_id = request_id.as_deref(),
                    trace_id = trace_id.as_deref(),
                    span_id = span_id.as_deref(),
                    "database unavailable"
                );
                Self::new(Code::Unavailable)
            }
            other => Self::internal(other),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut error = json!({
            "code": self.code.as_str(),
            "message": self.message.as_deref().unwrap_or(self.code.default_message()),
            "request_id": self.request_id.or_else(current_request_id),
        });
        if let Some(field) = self.field {
            error["field"] = json!(field);
        }
        if let Some(fix) = self.fix {
            error["fix"] = json!(fix);
        }
        let body = json!({ "error": error });
        let mut response = (self.code.status(), Json(body)).into_response();
        response
            .headers_mut()
            .insert("cache-control", axum::http::HeaderValue::from_static("no-store"));
        if let Some(secs) = self.retry_after_secs
            && let Ok(v) = axum::http::HeaderValue::from_str(&secs.to_string())
        {
            response.headers_mut().insert(axum::http::header::RETRY_AFTER, v);
        }
        response
    }
}
