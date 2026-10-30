//! This crate's operator routes in the OpenAPI document (the server crate merges the crates).

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(paths(
    crate::admin::list,
    crate::upload::upload,
    crate::admin::activate,
    crate::admin::retire,
    crate::preview::create,
))]
struct Operator;

/// Operator routes (`/api/v1/*`) served by this crate.
pub fn operator() -> utoipa::openapi::OpenApi {
    Operator::openapi()
}
