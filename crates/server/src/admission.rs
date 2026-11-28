//! Global in-flight cap (`kernel::config::MAX_CONCURRENT_REQUESTS`). Past it, new requests are refused with
//! `503 overloaded` instead of queueing without bound. The permit covers producing the response
//! head; streamed bodies are bounded by their own owners and by the connection's write stall
//! limit (`write_stall`).

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, Code,
    api_key::{classify_path, gateway_error_response},
};
use tokio::sync::Semaphore;

pub async fn limit(State(slots): State<Arc<Semaphore>>, req: Request, next: Next) -> Response {
    match slots.try_acquire() {
        Ok(_permit) => next.run(req).await,
        Err(_) => match classify_path(req.uri().path()) {
            Some(surface) => gateway_error_response(
                surface,
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "overloaded",
                "The gateway is busy. Retry shortly.",
            ),
            None => ApiError::new(Code::Overloaded).into_response(),
        },
    }
}
