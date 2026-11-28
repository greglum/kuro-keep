//! Keep each origin's platform paths to that origin. Crate routers register their routes on every
//! host; this guard answers JSON 404 for management paths on app or preview origins and for app
//! platform paths on the management origin, so they never reach the wrong handler or a fallback.

use axum::{extract::Request, middleware::Next, response::IntoResponse, response::Response};
use kernel::{ApiError, Code, config::OriginKind, context::RequestCtx};

pub async fn guard(req: Request, next: Next) -> Response {
    let Some(ctx) = req.extensions().get::<RequestCtx>().cloned() else {
        return ApiError::internal("missing request context").into_response();
    };
    let path = req.uri().path();
    let management_only = path.starts_with("/api/") || path.starts_with("/auth/");
    let app_only = releases::is_platform(path);
    let gateway_only = path.starts_with("/v1/") || path == "/mcp";
    let allowed = match ctx.origin.kind {
        OriginKind::Management => !app_only,
        OriginKind::App => !management_only,
        // The preview origin serves release files and the token exchange only.
        OriginKind::Preview => !management_only && !app_only && !gateway_only,
    };
    if allowed {
        next.run(req).await
    } else {
        ctx.err(Code::NotFound).into_response()
    }
}
