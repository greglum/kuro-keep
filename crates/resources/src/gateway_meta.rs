//! Response headers shared by `/v1/chat/completions`, `/v1/messages`, and `/v1/responses`.

use axum::{http::HeaderValue, response::Response};
use kernel::api_key::{ApiKeyAuth, HEADER_RATELIMIT_LIMIT, HEADER_RATELIMIT_REMAINING, HEADER_REQUEST_ID};
use uuid::Uuid;

pub(crate) struct Stamp<'a> {
    pub request_id: Uuid,
    pub route_id: Option<&'a str>,
    pub target_model: Option<&'a str>,
    pub rpm_limit: Option<i32>,
    pub rpm_remaining: Option<u32>,
}

impl<'a> Stamp<'a> {
    pub(crate) fn from_key(
        request_id: Uuid,
        key: &ApiKeyAuth,
        route_id: Option<&'a str>,
        target_model: Option<&'a str>,
    ) -> Self {
        Self {
            request_id,
            route_id,
            target_model,
            rpm_limit: key.rpm_limit,
            rpm_remaining: key.rpm_remaining,
        }
    }
}

pub(crate) fn apply(mut resp: Response, meta: Stamp<'_>) -> Response {
    let headers = resp.headers_mut();
    insert(headers, HEADER_REQUEST_ID, &meta.request_id.to_string());
    if let Some(route) = meta.route_id {
        insert(headers, "x-kurokeep-route", route);
    }
    if let Some(target) = meta.target_model {
        insert(headers, "x-kurokeep-target", target);
        insert(headers, "x-kurokeep-model", target);
    }
    if let Some(limit) = meta.rpm_limit {
        insert(headers, HEADER_RATELIMIT_LIMIT, &limit.to_string());
        let remaining = meta.rpm_remaining.unwrap_or(0);
        insert(headers, HEADER_RATELIMIT_REMAINING, &remaining.to_string());
    }
    resp
}

fn insert(headers: &mut axum::http::HeaderMap, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        headers.insert(name, v);
    }
}
