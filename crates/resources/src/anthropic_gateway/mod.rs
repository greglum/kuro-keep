//! Anthropic-compatible Messages API gateway (`POST /v1/messages`).
//! Authenticates via `kernel::api_key::ApiKeyAuth` (`x-api-key` or `Authorization: Bearer`),
//! shares `gateway_dispatch` for route resolution, guardrails, admission, and failover,
//! and formats responses and SSE streams in Anthropic's Messages wire envelope.

mod parse;
mod stream;
mod tools;

use std::collections::VecDeque;

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use kernel::{ApiError, Code, api_key::ApiKeyAuth, authz::Operation, context::RequestCtx, sha256_hex};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use self::stream::{StreamParams, anthropic_usage_json, map_stop_reason, stream_messages_response};
use crate::{
    gateway_dispatch::{self, DispatchResult, GatewayDispatchInput},
    guardrails::{
        engine::PolicySpec,
        output::{CollectedOutput, OutputGuardRef, collect_guarded_stream},
    },
    model::{StreamMsg, tools::parse_arguments_object},
    openai_gateway::stream::{attach_routing_headers, error_from_stream_code},
    state::State,
};

pub(crate) fn anthropic_error_parts(err: ApiError) -> (StatusCode, &'static str, String) {
    let (status, err_type) = match err.code {
        Code::ValidationFailed
        | Code::UnsupportedCapability
        | Code::UnsupportedOption
        | Code::KeyExpired
        | Code::DecisionInvalid => (StatusCode::BAD_REQUEST, "invalid_request_error"),
        Code::Unauthenticated => (StatusCode::UNAUTHORIZED, "authentication_error"),
        Code::Forbidden | Code::AppContextMismatch | Code::CsrfFailed => {
            (StatusCode::FORBIDDEN, "permission_error")
        }
        Code::NotFound | Code::UnknownOrigin => (StatusCode::NOT_FOUND, "not_found_error"),
        Code::Conflict | Code::IdempotencyConflict => (StatusCode::CONFLICT, "invalid_request_error"),
        Code::AllowanceExhausted => (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error"),
        Code::UpstreamFailed => (StatusCode::BAD_GATEWAY, "api_error"),
        Code::Overloaded | Code::Unavailable | Code::StoragePressure | Code::EgressBudgetExhausted => {
            (StatusCode::SERVICE_UNAVAILABLE, "overloaded_error")
        }
        Code::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "api_error"),
    };
    let fallback = match err.code {
        Code::Forbidden => "This API key does not have access to the requested resource.",
        Code::NotFound => "The requested resource or prompt was not found.",
        Code::IdempotencyConflict => "This Idempotency-Key was already used for a different request.",
        Code::KeyExpired => "This Idempotency-Key is outside its valid time window.",
        Code::AllowanceExhausted => "Quota or budget limit reached.",
        Code::Overloaded => "The gateway is busy. Retry shortly.",
        Code::UpstreamFailed => "An upstream model provider failed.",
        _ => "Request failed.",
    };
    let msg = err.message.unwrap_or_else(|| fallback.to_owned());
    (status, err_type, msg)
}

pub(crate) fn anthropic_error(err: ApiError) -> Response {
    let retry_after = err.retry_after_secs;
    let (status, err_type, msg) = anthropic_error_parts(err);
    let mut resp = (
        status,
        Json(json!({
            "type": "error",
            "error": {
                "type": err_type,
                "message": msg,
            }
        })),
    )
        .into_response();
    if let Some(secs) = retry_after
        && let Ok(v) = HeaderValue::from_str(&secs.to_string())
    {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// `POST /v1/messages`: native Anthropic Messages endpoint (JSON or streaming SSE).
pub async fn messages(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    key: ApiKeyAuth,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !key.allows(Operation::ModelGenerate) {
        return anthropic_error(ApiError::with_message(
            Code::Forbidden,
            "This API key lacks the model.generate scope.",
        ));
    }
    let anthropic_version = match parse::validate_anthropic_version(&headers) {
        Ok(v) => v,
        Err(e) => return anthropic_error(e),
    };
    // Check app membership before parsing prompts so unauthorized principals cannot probe prompts.
    if let Err(e) = gateway_dispatch::check_app_access(&state, &key).await {
        return anthropic_error(e);
    }
    let parsed = match parse::parse_and_prepare(&state, &key.app_id, &headers, &body).await {
        Ok(p) => p,
        Err(e) => return anthropic_error(e),
    };
    let hash_bytes = match serde_json::to_vec(&(
        "anthropic.messages.v1",
        anthropic_version,
        &parsed.model,
        &parsed.system,
        &parsed.messages,
        &parsed.tools,
        &parsed.tool_choice,
        parsed.parallel_tool_calls,
        &parsed.provider_options,
        parsed.max_tokens,
        parsed.stream,
    )) {
        Ok(b) => b,
        Err(e) => return anthropic_error(ApiError::internal(e)),
    };
    let raw_input_hash = sha256_hex(hash_bytes);
    let estimated_input_tokens = parsed.estimated_input_tokens();
    let has_tool_history = parsed.has_tool_history();
    let mut dispatch = GatewayDispatchInput {
        model: parsed.model,
        system: parsed.system,
        system_segments: Vec::new(),
        chain_guard: None,
        messages: parsed.messages,
        tools: parsed.tools,
        tool_choice: parsed.tool_choice,
        parallel_tool_calls: parsed.parallel_tool_calls,
        response_format: None,
        provider_options: parsed.provider_options,
        max_tokens: parsed.max_tokens,
        stream: parsed.stream,
        raw_input_hash,
        estimated_input_tokens,
        has_tool_history,
    };

    match gateway_dispatch::execute(&state, &ctx, &key, &headers, &mut dispatch).await {
        DispatchResult::Ready {
            mut rx,
            mut pending,
            req_id,
            target_model,
            route_id,
            output_policies,
        } => {
            let msg_id = format!("msg_{}", req_id.simple());
            if dispatch.stream {
                return stream_messages_response(StreamParams {
                    rx,
                    pending,
                    id: msg_id,
                    model: dispatch.model,
                    input_tokens: dispatch.estimated_input_tokens.max(0),
                    db: state.kernel.db.clone(),
                    metrics: state.metrics.clone(),
                    request_id: req_id,
                    app_id: key.app_id,
                    principal_id: key.principal.id,
                    api_key_id: Some(key.id),
                    output_policies,
                    response_format: None,
                    route_id,
                    target_model,
                });
            }

            collect_json_response(
                &state,
                &key,
                &dispatch.model,
                route_id.as_deref(),
                &target_model,
                req_id,
                msg_id,
                &output_policies,
                &mut rx,
                &mut pending,
            )
            .await
        }
        DispatchResult::Duplicate(resp) => resp,
        DispatchResult::Refused(err) => anthropic_error(err),
    }
}

#[allow(clippy::too_many_arguments)]
async fn collect_json_response(
    state: &State,
    key: &ApiKeyAuth,
    public_model: &str,
    route_id: Option<&str>,
    target_model: &str,
    req_id: Uuid,
    msg_id: String,
    output_policies: &[PolicySpec],
    rx: &mut mpsc::Receiver<StreamMsg>,
    pending: &mut VecDeque<StreamMsg>,
) -> Response {
    let guard = OutputGuardRef {
        db: &state.kernel.db,
        metrics: &state.metrics,
        request_id: req_id,
        app_id: &key.app_id,
        principal_id: key.principal.id,
        api_key_id: Some(key.id),
        policies: output_policies,
        response_format: None,
    };
    match collect_guarded_stream(rx, pending, guard).await {
        CollectedOutput::Ok {
            content,
            tool_calls,
            finish_reason,
            input_tokens,
            output_tokens,
            breakdown,
        } => {
            let mut blocks = Vec::new();
            if !content.is_empty() || tool_calls.is_empty() {
                blocks.push(json!({
                    "type": "text",
                    "text": content,
                }));
            }
            for tc in &tool_calls {
                let Ok(args) = parse_arguments_object(&tc.arguments) else {
                    return anthropic_error(ApiError::new(Code::UpstreamFailed));
                };
                blocks.push(json!({
                    "type": "tool_use",
                    "id": tc.id,
                    "name": tc.name,
                    "input": Value::Object(args),
                }));
            }
            let stop_reason = map_stop_reason(finish_reason, !tool_calls.is_empty());
            let mut resp = Json(json!({
                "id": msg_id,
                "type": "message",
                "role": "assistant",
                "model": public_model,
                "content": blocks,
                "stop_reason": stop_reason,
                "stop_sequence": Value::Null,
                "usage": anthropic_usage_json(input_tokens, output_tokens, breakdown),
            }))
            .into_response();
            attach_routing_headers(&mut resp, route_id, target_model);
            resp
        }
        CollectedOutput::Blocked(msg) => {
            anthropic_error(ApiError::with_message(Code::ValidationFailed, msg).field("guardrail"))
        }
        CollectedOutput::BufferLimitExceeded => anthropic_error(
            ApiError::with_message(
                Code::ValidationFailed,
                "Response exceeded guardrail buffer limit.",
            )
            .field("guardrail"),
        ),
        CollectedOutput::GuardrailError(e) => anthropic_error(e),
        CollectedOutput::StreamError(code) => anthropic_error(error_from_stream_code(code)),
        CollectedOutput::UnexpectedEof => anthropic_error(ApiError::new(Code::UpstreamFailed)),
    }
}
