//! Request extractors whose rejections use the stable error body, and the shared list paging rule.

use axum::{
    extract::{FromRequest, FromRequestParts, Path, Query, Request},
    http::request::Parts,
};
use serde::de::DeserializeOwned;

use crate::error::ApiError;

/// A JSON body (`content-type: application/json`); any rejection is `validation_failed`.
pub struct Body<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, s: &S) -> Result<Self, Self::Rejection> {
        axum::Json::<T>::from_request(req, s)
            .await
            .map(|axum::Json(v)| Self(v))
            // JSON rejection text can include request values.
            .map_err(|_| ApiError::validation("The JSON body is invalid."))
    }
}

/// A query string; any rejection is `validation_failed`.
pub struct Params<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned + Send> FromRequestParts<S> for Params<T> {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, s: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, s)
            .await
            .map(|Query(v)| Self(v))
            .map_err(|_| ApiError::validation("The query string is invalid."))
    }
}

/// Path parameters; any rejection is `validation_failed`.
pub struct PathArgs<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned + Send> FromRequestParts<S> for PathArgs<T> {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, s: &S) -> Result<Self, Self::Rejection> {
        Path::<T>::from_request_parts(parts, s)
            .await
            .map(|Path(v)| Self(v))
            .map_err(|_| ApiError::validation("The path is invalid."))
    }
}

/// List page size: default 50, clamped to 1..=200.
pub fn page_limit(limit: Option<i64>) -> i64 {
    limit.unwrap_or(50).clamp(1, 200)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn body_rejection_does_not_echo_the_invalid_value() {
        let request = axum::http::Request::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from(r#""private-payload""#))
            .expect("request");
        let Err(error) = Body::<u32>::from_request(request, &()).await else {
            panic!("expected JSON type mismatch");
        };
        assert_eq!(error.code, crate::error::Code::ValidationFailed);
        assert_eq!(error.message.as_deref(), Some("The JSON body is invalid."));
    }
}
