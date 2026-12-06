//! Keep each origin's platform paths to that origin. Crate routers register their routes on every
//! host; this guard answers JSON 404 for management paths on app or preview origins and for app
//! platform paths on the management origin, so they never reach the wrong handler or a fallback.

use axum::{
    extract::Request,
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, Code,
    api_key::{classify_path, gateway_error_response, mcp_modern_headers},
    config::OriginKind,
    context::RequestCtx,
};

fn is_json_response(resp: &Response) -> bool {
    resp.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"))
}

pub async fn guard(req: Request, next: Next) -> Response {
    let Some(ctx) = req.extensions().get::<RequestCtx>().cloned() else {
        return ApiError::internal("missing request context").into_response();
    };
    let path = req.uri().path();
    let management_only = path.starts_with("/api/") || path.starts_with("/auth/");
    let app_only = releases::is_platform(path);
    let surface = classify_path(path);
    let gateway_only = surface.is_some();
    let mcp_modern = mcp_modern_headers(req.headers());
    let allowed = match ctx.origin.kind {
        OriginKind::Management => !app_only,
        OriginKind::App => !management_only,
        // The preview origin serves release files and the token exchange only.
        OriginKind::Preview => !management_only && !app_only && !gateway_only,
    };
    if allowed {
        let resp = next.run(req).await;
        if let Some(surface) = surface
            && !is_json_response(&resp)
        {
            match resp.status() {
                StatusCode::PAYLOAD_TOO_LARGE => {
                    return gateway_error_response(
                        surface,
                        mcp_modern,
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "invalid_request_error",
                        "payload_too_large",
                        "Request body exceeds maximum allowed size.",
                    );
                }
                StatusCode::REQUEST_TIMEOUT => {
                    return gateway_error_response(
                        surface,
                        mcp_modern,
                        StatusCode::REQUEST_TIMEOUT,
                        "timeout_error",
                        "request_timeout",
                        "Request timed out before completion.",
                    );
                }
                _ => {}
            }
        }
        resp
    } else if let Some(surface) = surface {
        gateway_error_response(
            surface,
            mcp_modern,
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "not_found",
            "Not found.",
        )
    } else {
        ctx.err(Code::NotFound).into_response()
    }
}

#[cfg(test)]
mod tests {
    use std::{net::IpAddr, sync::Arc};

    use axum::{
        Extension, Router,
        body::{Body, to_bytes},
        http::{HeaderMap, Request, StatusCode},
        middleware,
        routing::post,
    };
    use kernel::{
        config::{OriginConfig, OriginKind},
        context::RequestCtx,
        trace_context::TraceContext,
    };
    use sqlx::types::Uuid;
    use tower::ServiceExt;
    use tower_http::limit::RequestBodyLimitLayer;

    use super::guard;

    fn test_ctx() -> RequestCtx {
        RequestCtx {
            id: Uuid::nil(),
            origin: Arc::new(OriginConfig {
                host: "app.localhost".into(),
                kind: OriginKind::App,
                app: Some("app1".into()),
                public_url: "http://app.localhost".into(),
                login: None,
            }),
            preview_label: None,
            client_ip: Some("127.0.0.1".parse::<IpAddr>().expect("ip")),
            trace: TraceContext::from_headers(&HeaderMap::new(), 0.0, false),
        }
    }

    #[tokio::test]
    async fn gateway_body_limit_uses_surface_json_envelope() {
        let app = Router::new()
            .route("/v1/messages", post(|| async { "ok" }))
            .route("/v1/responses", post(|| async { "ok" }))
            .layer(RequestBodyLimitLayer::new(8))
            .layer(middleware::from_fn(guard))
            .layer(Extension(test_ctx()));

        let req_msg = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-length", "32")
            .body(Body::from("01234567890123456789012345678901"))
            .expect("req");
        let r1 = app.clone().oneshot(req_msg).await.expect("resp");
        assert_eq!(r1.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let b1 = to_bytes(r1.into_body(), 4096).await.expect("bytes");
        let v1: serde_json::Value = serde_json::from_slice(&b1).expect("json");
        assert_eq!(v1["type"], "error");
        assert_eq!(v1["error"]["type"], "invalid_request_error");

        let req_resp = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("content-length", "32")
            .body(Body::from("01234567890123456789012345678901"))
            .expect("req");
        let r2 = app.oneshot(req_resp).await.expect("resp");
        assert_eq!(r2.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let b2 = to_bytes(r2.into_body(), 4096).await.expect("bytes");
        let v2: serde_json::Value = serde_json::from_slice(&b2).expect("json");
        assert_eq!(v2["error"]["code"], "payload_too_large");
    }
}
