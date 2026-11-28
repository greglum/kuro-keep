//! Keep each origin's platform paths to that origin. Crate routers register their routes on every
//! host; this guard answers JSON 404 for management paths on app or preview origins and for app
//! platform paths on the management origin, so they never reach the wrong handler or a fallback.

use axum::{
    extract::Request,
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, Code,
    api_key::{classify_path, gateway_error_response},
    config::OriginKind,
    context::RequestCtx,
};

pub async fn guard(req: Request, next: Next) -> Response {
    let Some(ctx) = req.extensions().get::<RequestCtx>().cloned() else {
        return ApiError::internal("missing request context").into_response();
    };
    let path = req.uri().path();
    let management_only = path.starts_with("/api/") || path.starts_with("/auth/");
    let app_only = releases::is_platform(path);
    let surface = classify_path(path);
    let gateway_only = surface.is_some();
    let allowed = match ctx.origin.kind {
        OriginKind::Management => !app_only,
        OriginKind::App => !management_only,
        // The preview origin serves release files and the token exchange only.
        OriginKind::Preview => !management_only && !app_only && !gateway_only,
    };
    if allowed {
        next.run(req).await
    } else if let Some(surface) = surface {
        gateway_error_response(
            surface,
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "not_found",
            "Not found.",
        )
    } else {
        ctx.err(Code::NotFound).into_response()
    }
}
