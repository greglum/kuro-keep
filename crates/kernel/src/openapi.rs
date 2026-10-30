//! Shared OpenAPI pieces: the stable error body every route answers on refusal. Route documents
//! are assembled by the server crate from each crate's annotated handlers.

use utoipa::ToSchema;

/// The error body of every refusal: `{"error": {...}}`.
#[derive(ToSchema)]
#[allow(dead_code)] // Schema only; `ApiError` renders the body.
pub struct ErrorBody {
    pub error: ErrorDetail,
}

#[derive(ToSchema)]
#[allow(dead_code)]
pub struct ErrorDetail {
    /// Stable code, such as `validation_failed`, `unsupported_option`, `forbidden`,
    /// `allowance_exhausted` or `idempotency_conflict`.
    pub code: String,
    /// Safe, human-readable detail. Never SQL, provider bodies, secrets or model text.
    pub message: String,
    /// The request id (a UUID), for support and `GET /_mw/api/v1/requests/{id}`.
    pub request_id: Option<String>,
    /// JSON pointer (RFC 6901) to the request body field at fault, when there is one.
    pub field: Option<String>,
    /// One short sentence of what to do.
    pub fix: Option<String>,
}
