//! OpenAI-compatible `/v1/chat/completions` handler (JSON, prompt rendering, guardrails, and failover routing).

use std::collections::VecDeque;

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use kernel::{ApiError, Code, api_key::ApiKeyAuth, authz::Operation, context::RequestCtx, sha256_hex};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    openai_error,
    parse::parse_and_prepare,
    stream::{
        StreamParams, collected_failure_error, map_finish_reason, openai_usage_json, stream_chat_response,
    },
    tools::openai_tool_calls_json,
};
use crate::{
    gateway_dispatch::{self, DispatchResult, GatewayDispatchInput},
    guardrails::{
        engine::PolicySpec,
        output::{CollectedOutput, OutputGuardRef, collect_guarded_stream},
    },
    model::StreamMsg,
    state::State,
};

/// `POST /v1/chat/completions`: OpenAI-compatible chat completions (streaming SSE or JSON).
pub async fn chat_completions(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    key: ApiKeyAuth,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let plain = |resp: Response| {
        crate::gateway_meta::apply(
            resp,
            crate::gateway_meta::Stamp::from_key(ctx.id, &key, None, None),
        )
    };
    if !key.allows(Operation::ModelGenerate) {
        return plain(openai_error(ApiError::with_message(
            Code::Forbidden,
            "This API key lacks the model.generate scope.",
        )));
    }
    // Check app membership before parsing prompts so unauthorized principals cannot probe prompts
    // by referencing `x-kurokeep-prompt` or `kurokeep.prompt_id`.
    if let Err(e) = gateway_dispatch::check_app_access(&state, &key).await {
        return plain(openai_error(e));
    }
    let parsed = match parse_and_prepare(&state, &key.app_id, &headers, &body).await {
        Ok(p) => p,
        Err(e) => return plain(openai_error(e)),
    };
    // Fingerprint the original request before input guardrails redact fields, so two distinct
    // bodies that redact to the same placeholder still trigger 409 idempotency conflict.
    // Preserve both legacy hashes (4-tuple without tools, 7-tuple with tools) when
    // `response_format` is absent so in-flight retries never 409 across rollout.
    let hash_bytes = if let Some(rf) = &parsed.response_format {
        serde_json::to_vec(&(
            &parsed.model,
            &parsed.system,
            &parsed.messages,
            &parsed.tools,
            &parsed.tool_choice,
            parsed.parallel_tool_calls,
            rf,
            parsed.max_tokens,
        ))
    } else if !parsed.uses_tools() && parsed.tool_choice.is_none() {
        serde_json::to_vec(&(&parsed.model, &parsed.system, &parsed.messages, parsed.max_tokens))
    } else {
        serde_json::to_vec(&(
            &parsed.model,
            &parsed.system,
            &parsed.messages,
            &parsed.tools,
            &parsed.tool_choice,
            parsed.parallel_tool_calls,
            parsed.max_tokens,
        ))
    };
    let raw_input_hash = match hash_bytes {
        Ok(b) => match crate::model::sampling::merge_hash(b, &parsed.sampling) {
            Ok(bytes) => sha256_hex(bytes),
            Err(e) => return plain(openai_error(e)),
        },
        Err(e) => return plain(openai_error(ApiError::internal(e))),
    };
    let has_tool_history = parsed.has_tool_history();
    let include_usage = parsed.include_usage;
    let mut dispatch = GatewayDispatchInput {
        model: parsed.model,
        system: parsed.system,
        system_segments: Vec::new(),
        cache: Default::default(),
        chain_guard: None,
        messages: parsed.messages,
        tools: parsed.tools,
        tool_choice: parsed.tool_choice,
        parallel_tool_calls: parsed.parallel_tool_calls,
        response_format: parsed.response_format,
        provider_options: None,
        max_tokens: parsed.max_tokens,
        stream: parsed.stream,
        raw_input_hash,
        has_tool_history,
        sampling: parsed.sampling,
    };

    match gateway_dispatch::execute(&state, &ctx, &key, &headers, &mut dispatch).await {
        DispatchResult::Ready {
            mut rx,
            mut pending,
            req_id,
            target_model,
            route_id,
            output_policies,
            abort,
            ..
        } => {
            let cmpl_id = format!("chatcmpl-{}", req_id.simple());
            let created = time::OffsetDateTime::now_utc().unix_timestamp();

            let resp = if dispatch.stream {
                stream_chat_response(StreamParams {
                    rx,
                    pending,
                    id: cmpl_id,
                    model: dispatch.model,
                    created,
                    include_usage,
                    db: state.kernel.db.clone(),
                    metrics: state.metrics.clone(),
                    request_id: req_id,
                    app_id: key.app_id.clone(),
                    principal_id: key.principal.id,
                    api_key_id: Some(key.id),
                    output_policies,
                    response_format: dispatch.response_format,
                    abort,
                })
            } else {
                collect_json_response(
                    &state,
                    &key,
                    &dispatch.model,
                    req_id,
                    cmpl_id,
                    created,
                    &output_policies,
                    dispatch.response_format.as_ref(),
                    &mut rx,
                    &mut pending,
                    &abort,
                )
                .await
            };
            crate::gateway_meta::apply(
                resp,
                crate::gateway_meta::Stamp::from_key(
                    ctx.id,
                    &key,
                    route_id.as_deref(),
                    Some(target_model.as_str()),
                ),
            )
        }
        DispatchResult::Duplicate(resp) => plain(resp),
        DispatchResult::Refused(err) => plain(openai_error(err)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn collect_json_response(
    state: &State,
    key: &ApiKeyAuth,
    public_model: &str,
    req_id: Uuid,
    cmpl_id: String,
    created: i64,
    output_policies: &[PolicySpec],
    response_format: Option<&crate::model::ResponseFormat>,
    rx: &mut mpsc::Receiver<StreamMsg>,
    pending: &mut VecDeque<StreamMsg>,
    abort: &crate::model::StreamAbort,
) -> Response {
    let guard = OutputGuardRef {
        db: &state.kernel.db,
        metrics: &state.metrics,
        request_id: req_id,
        app_id: &key.app_id,
        principal_id: key.principal.id,
        api_key_id: Some(key.id),
        policies: output_policies,
        response_format,
        abort: Some(abort),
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
            let mut message = json!({
                "role": "assistant",
                "content": if content.is_empty() && !tool_calls.is_empty() {
                    Value::Null
                } else {
                    Value::String(content)
                },
            });
            if !tool_calls.is_empty() {
                message["tool_calls"] = Value::Array(openai_tool_calls_json(&tool_calls));
            }
            let mapped_finish = if !tool_calls.is_empty() && matches!(finish_reason, None | Some("stop")) {
                "tool_calls"
            } else {
                map_finish_reason(finish_reason)
            };
            let usage = match (input_tokens, output_tokens) {
                (Some(i), Some(o)) => Some(openai_usage_json(i, o, breakdown)),
                _ => None,
            };
            Json(json!({
                "id": cmpl_id,
                "object": "chat.completion",
                "created": created,
                "model": public_model,
                "choices": [{
                    "index": 0,
                    "message": message,
                    "finish_reason": mapped_finish,
                }],
                "usage": usage,
            }))
            .into_response()
        }
        failed => openai_error(collected_failure_error(failed)),
    }
}
