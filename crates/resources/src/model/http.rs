use std::time::Duration;

use serde_json::Value;

use super::ProviderError;
use crate::egress;

/// HTTP client for provider endpoints: no retries, no redirects, no proxy from the
/// environment. Names resolve through the egress policy, which checks every address and
/// connects only to the checked ones; IP literals were checked when saved and at admission.
pub fn http_client(timeout: Duration, reach: egress::Reach) -> Result<reqwest::Client, String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "canonical egress-pinned HTTP client builder"
    )]
    reqwest::Client::builder()
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5).min(timeout))
        .read_timeout(timeout)
        .dns_resolver(std::sync::Arc::new(egress::Pinned { reach }))
        .https_only(!reach.allow_private)
        .build()
        .map_err(|e| format!("cannot build provider client: {e}"))
}

/// A fixed description of an HTTP failure; error text can echo request content.
fn http_kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "provider request timed out"
    } else if e.is_connect() {
        "provider connection failed or was refused by egress policy"
    } else if e.is_body() || e.is_decode() {
        "provider body failed"
    } else {
        "provider request failed"
    }
}

/// HTTP statuses treated as target health faults rather than caller request validation errors.
pub(crate) fn is_target_fault_status(status: u16) -> bool {
    !matches!(status, 400 | 409 | 413 | 422)
}

/// A send failure. Only a failure to connect (refused, DNS, egress policy, TLS handshake) or to
/// build the request proves that no request bytes reached the provider. Local builder failures
/// are caller/request issues rather than target health faults.
pub(crate) fn send_error(e: reqwest::Error) -> ProviderError {
    if e.is_builder() {
        ProviderError::not_sent_with_fault(http_kind(&e), false)
    } else if e.is_connect() {
        ProviderError::not_sent(http_kind(&e))
    } else {
        ProviderError::ambiguous(http_kind(&e))
    }
}

/// A non-success status. The request arrived, so it is ambiguous; the body is never read
/// because it can echo the prompt.
pub(crate) fn status_error(status: reqwest::StatusCode) -> ProviderError {
    let code = status.as_u16();
    let cause = match code {
        429 => "provider rate limited the request",
        400..=499 => "provider rejected the request",
        _ => "provider returned a server error",
    };
    ProviderError::ambiguous_with_fault(cause, is_target_fault_status(code))
}

/// Read a whole response body, refusing one larger than `cap` bytes. Too large is ambiguous:
/// the request arrived.
pub(crate) async fn read_capped(resp: reqwest::Response, cap: usize) -> Result<Vec<u8>, ProviderError> {
    use futures::StreamExt;
    let mut body = Vec::new();
    let mut chunks = resp.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| body_error(&e))?;
        if body.len() + chunk.len() > cap {
            return Err(ProviderError::ambiguous("provider response too large"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Read a whole embed answer as JSON, refusing one larger than `cap` bytes.
pub(crate) async fn read_json(resp: reqwest::Response, cap: usize) -> Result<Value, ProviderError> {
    let body = read_capped(resp, cap).await?;
    serde_json::from_slice(&body).map_err(|_| ProviderError::ambiguous("invalid provider embed body"))
}

/// Exactly `inputs` vectors of `dims` floats; a server that ignored the dimension fails here.
pub(crate) fn vectors(v: &Value, inputs: usize, dims: usize) -> Result<Vec<Vec<f32>>, ProviderError> {
    let vectors: Vec<Vec<f32>> = serde_json::from_value(v.clone())
        .map_err(|_| ProviderError::ambiguous("invalid provider embedding"))?;
    if vectors.len() != inputs || vectors.iter().any(|x| x.len() != dims) {
        return Err(ProviderError::ambiguous("provider embed shape mismatch"));
    }
    Ok(vectors)
}

/// Largest embed response accepted: about 32 bytes per JSON number plus room for the envelope,
/// never more than 64 MiB.
pub(crate) fn embed_cap(inputs: usize, dimensions: u32) -> usize {
    (64usize << 10)
        .saturating_add(inputs.saturating_mul(dimensions as usize).saturating_mul(32))
        .min(64 << 20)
}

/// A body read failure after the response started.
pub(crate) fn body_error(e: &reqwest::Error) -> ProviderError {
    ProviderError::ambiguous(http_kind(e))
}

#[cfg(test)]
mod tests {
    use axum::{Router, http::StatusCode, response::Redirect, routing::get};

    use super::*;

    #[tokio::test]
    async fn provider_http_returns_redirect_without_following_it() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture listener");
        let addr = listener.local_addr().expect("fixture address");
        let app = Router::new()
            .route("/", get(|| async { Redirect::to("/other") }))
            .route("/other", get(|| async { StatusCode::NO_CONTENT }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = http_client(
            Duration::from_secs(2),
            egress::Reach {
                allow_private: true,
                ..Default::default()
            },
        )
        .expect("provider client");
        let response = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect("fixture redirect");
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        server.abort();
    }

    #[test]
    fn status_error_classifies_caller_vs_target_faults() {
        for caller in [
            StatusCode::BAD_REQUEST,
            StatusCode::CONFLICT,
            StatusCode::PAYLOAD_TOO_LARGE,
            StatusCode::UNPROCESSABLE_ENTITY,
        ] {
            let err = status_error(caller);
            assert!(!err.no_charge_proof, "status {caller}");
            assert!(!err.target_fault, "status {caller} should not fault target");
        }
        for target in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::GATEWAY_TIMEOUT,
        ] {
            let err = status_error(target);
            assert!(!err.no_charge_proof, "status {target}");
            assert!(err.target_fault, "status {target} should fault target");
        }
    }
}
