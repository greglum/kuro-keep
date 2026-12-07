//! The OpenAPI documents, generated from the handlers' annotations in each crate:
//! `GET /_mw/api/v1/openapi.json` (the app surface, for app sessions) and
//! `GET /api/v1/admin/openapi.json` (the operator surface, for operators). The test below fails
//! when a mounted `/api/v1` or `/_mw/api/v1` route is missing from its document, or a documented
//! one is not mounted.

use std::sync::OnceLock;

use axum::{
    Router,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::get,
};
use kernel::{
    ApiResult, Code, Kernel,
    context::{AppSession, Operator, RequestCtx},
};
use utoipa::{
    OpenApi,
    openapi::{self, InfoBuilder},
};

#[derive(OpenApi)]
#[openapi(paths(app_document))]
struct AppSelf;

#[derive(OpenApi)]
#[openapi(paths(operator_document))]
struct OperatorSelf;

fn info(title: &str) -> openapi::Info {
    InfoBuilder::new()
        .title(title)
        .version(env!("CARGO_PKG_VERSION"))
        .description(Some(
            "Generated from Kurokeep's route annotations. Errors share one body: \
             {error: {code, message, request_id, field?, fix?}}.",
        ))
        .build()
}

/// The app surface: `/_mw/api/v1/*`.
pub fn app() -> openapi::OpenApi {
    let mut doc = resources::openapi::app();
    doc.merge(AppSelf::openapi());
    doc.info = info("Kurokeep app API");
    doc
}

/// The operator surface: `/api/v1/*`.
pub fn operator() -> openapi::OpenApi {
    let mut doc = access::openapi::operator();
    doc.merge(releases::openapi::operator());
    doc.merge(resources::openapi::operator());
    doc.merge(OperatorSelf::openapi());
    doc.info = info("Kurokeep operator API");
    doc
}

fn json(cell: &'static OnceLock<String>, build: fn() -> openapi::OpenApi) -> Response {
    let body = cell.get_or_init(|| build().to_json().unwrap_or_else(|_| "{}".to_owned()));
    ([(header::CONTENT_TYPE, "application/json")], body.clone()).into_response()
}

/// This document.
#[utoipa::path(get, path = "/_mw/api/v1/openapi.json", tag = "app",
    responses((status = 200, description = "The app surface's OpenAPI document", body = serde_json::Value),
              (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
              (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
async fn app_document(
    State(kernel): State<Kernel>,
    ctx: RequestCtx,
    session: AppSession,
) -> ApiResult<Response> {
    let mut conn = kernel.db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, session.session.principal.id, &session.app_id).await? {
        return Err(ctx.err(Code::Forbidden));
    }
    drop(conn);
    static DOC: OnceLock<String> = OnceLock::new();
    Ok(json(&DOC, app))
}

/// This document.
#[utoipa::path(get, path = "/api/v1/admin/openapi.json", tag = "session",
    responses((status = 200, description = "The operator surface's OpenAPI document", body = serde_json::Value),
              (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody)))]
async fn operator_document(_op: Operator) -> Response {
    static DOC: OnceLock<String> = OnceLock::new();
    json(&DOC, operator)
}

pub fn router() -> Router<Kernel> {
    Router::new()
        .route("/_mw/api/v1/openapi.json", get(app_document))
        .route("/api/v1/admin/openapi.json", get(operator_document))
}

#[cfg(test)]
#[path = "openapi/tests.rs"]
mod tests;
