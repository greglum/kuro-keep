//! OpenAI Responses API gateway routes (`POST /v1/responses`, `GET /v1/responses/{id}`,
//! `DELETE /v1/responses/{id}`).

mod chain;
mod parse;
pub(crate) mod store;
mod stream;
mod wire;

use std::collections::VecDeque;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State as AxState, rejection::PathRejection},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use kernel::{ApiError, Code, api_key::ApiKeyAuth, authz::Operation, context::RequestCtx, sha256_hex};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::mpsc;
use uuid::Uuid;

use self::{
    chain::{TurnItemRef, assemble_turn, prepare_storage},
    parse::{NormalizedItem, format_response_id, item_to_json, parse_request, parse_response_id},
    store::{commit_response, delete_response, get_response},
    stream::{StreamParams, stream_response},
    wire::{
        ResponseMeta, build_output_items, completion_status, responses_tools_json, responses_usage_json,
        text_format_json, tool_choice_json,
    },
};
use crate::{
    gateway_dispatch::{self, DispatchResult, GatewayDispatchInput},
    guardrails::{
        engine::PolicySpec,
        output::{CollectedOutput, OutputGuardRef, collect_guarded_stream},
    },
    model::{Message, ResponseFormat, StreamMsg},
    openai_gateway::{
        openai_error,
        stream::{attach_routing_headers, collected_failure_error},
    },
    state::State,
    threads::guard::require_threads_enabled,
};

fn materialized_input_items(refs: &[TurnItemRef], system_segments: &[String], messages: &[Message]) -> Value {
    let items: Vec<Value> = refs
        .iter()
        .map(|r| match r {
            TurnItemRef::System { role, seg_idx } => item_to_json(&NormalizedItem::Message {
                role: role.clone(),
                text: system_segments.get(*seg_idx).cloned().unwrap_or_default(),
            }),
            TurnItemRef::Message { msg_idx, role } => item_to_json(&NormalizedItem::Message {
                role: role.clone(),
                text: messages
                    .get(*msg_idx)
                    .map_or("", |m| m.content.as_str())
                    .to_owned(),
            }),
            TurnItemRef::FunctionCall { msg_idx, tc_idx } => messages
                .get(*msg_idx)
                .and_then(|m| m.tool_calls.get(*tc_idx))
                .map_or_else(
                    || json!({}),
                    |tc| item_to_json(&NormalizedItem::FunctionCall(tc.clone())),
                ),
            TurnItemRef::FunctionCallOutput { msg_idx } => {
                let msg = messages.get(*msg_idx);
                item_to_json(&NormalizedItem::FunctionCallOutput {
                    call_id: msg
                        .and_then(|m| m.tool_call_id.as_deref())
                        .unwrap_or("")
                        .to_owned(),
                    output: msg.map_or("", |m| m.content.as_str()).to_owned(),
                })
            }
        })
        .collect();
    Value::Array(items)
}

/// `POST /v1/responses`: OpenAI Responses API endpoint (sync JSON or named SSE streaming).
pub async fn create(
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
    // Check app membership before parsing prompts so unauthorized principals cannot probe prompts.
    if let Err(e) = gateway_dispatch::check_app_access(&state, &key).await {
        return plain(openai_error(e));
    }
    let parsed = match parse_request(&state, &key.app_id, &headers, &body).await {
        Ok(p) => p,
        Err(e) => return plain(openai_error(e)),
    };
    let storage = match prepare_storage(
        &state,
        &key.app_id,
        key.principal.id,
        parsed.store,
        parsed.previous_response_id,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => return plain(openai_error(e)),
    };
    let sampling = parsed.sampling.clone();
    let store_flag = parsed.store;
    let assembled = match assemble_turn(&state.kernel.config.limits, parsed, &storage.ancestors) {
        Ok(a) => a,
        Err(e) => return plain(openai_error(e)),
    };
    let hash_bytes = match serde_json::to_vec(&(
        "openai.responses.v1",
        &assembled.model,
        storage.previous_response_id,
        store_flag,
        &assembled.raw_system,
        &assembled.raw_input_items,
        &assembled.prompt_usr_text,
        &assembled.tools,
        &assembled.tool_choice,
        assembled.parallel_tool_calls,
        &assembled.response_format,
        &assembled.provider_options,
        &assembled.reasoning,
        &assembled.metadata,
        assembled.max_output_tokens,
        assembled.stream,
    )) {
        Ok(b) => match crate::model::sampling::merge_hash(b, &sampling) {
            Ok(bytes) => bytes,
            Err(e) => return plain(openai_error(e)),
        },
        Err(e) => return plain(openai_error(ApiError::internal(e))),
    };
    let chain_guard = storage.previous_response_id.map(|_| store::ResponseChainGuard {
        app_id: key.app_id.clone(),
        principal_id: key.principal.id,
        expected_generation: storage.threads_generation,
        ancestor_ids: storage.ancestor_ids.clone(),
        signature_origins: assembled.signature_origins,
    });
    let mut dispatch = GatewayDispatchInput {
        model: assembled.model,
        system: assembled.raw_system,
        system_segments: assembled.system_segments,
        cache: Default::default(),
        chain_guard,
        messages: assembled.messages,
        tools: assembled.tools,
        tool_choice: assembled.tool_choice,
        parallel_tool_calls: assembled.parallel_tool_calls,
        response_format: assembled.response_format,
        provider_options: assembled.provider_options,
        max_tokens: assembled.max_output_tokens,
        stream: assembled.stream,
        raw_input_hash: sha256_hex(hash_bytes),
        has_tool_history: assembled.has_tool_history,
        sampling,
    };

    match gateway_dispatch::execute(&state, &ctx, &key, &headers, &mut dispatch).await {
        DispatchResult::Ready {
            mut rx,
            mut pending,
            req_id,
            target_model,
            route_id,
            output_policies,
            ..
        } => {
            let input_items = materialized_input_items(
                &assembled.turn_item_refs,
                &dispatch.system_segments,
                &dispatch.messages,
            );
            let instructions = assembled
                .instructions_seg_idx
                .and_then(|idx| dispatch.system_segments.get(idx).cloned());
            let route_hdr = route_id.clone();
            let target_hdr = target_model.clone();
            let meta = ResponseMeta {
                response_id: Uuid::now_v7(),
                created_at: OffsetDateTime::now_utc(),
                public_model: dispatch.model,
                target_model,
                route_id,
                request_id: req_id,
                app_id: key.app_id.clone(),
                principal_id: key.principal.id,
                api_key_id: Some(key.id),
                previous_response_id: storage.previous_response_id,
                chain_depth: storage.chain_depth,
                expected_generation: storage.threads_generation,
                should_store: storage.should_store,
                instructions,
                input_items,
                tools: responses_tools_json(&dispatch.tools),
                tool_choice: tool_choice_json(dispatch.tool_choice.as_ref()),
                parallel_tool_calls: dispatch.parallel_tool_calls,
                max_output_tokens: i32::try_from(dispatch.max_tokens).unwrap_or(i32::MAX),
                text_format: text_format_json(dispatch.response_format.as_ref()),
                reasoning: assembled.reasoning,
                metadata: Value::Object(assembled.metadata),
            };
            let resp = if dispatch.stream {
                stream_response(StreamParams {
                    rx,
                    pending,
                    db: state.kernel.db.clone(),
                    metrics: state.metrics.clone(),
                    output_policies,
                    response_format: dispatch.response_format,
                    meta,
                })
            } else {
                collect_json_response(
                    &state,
                    meta,
                    &output_policies,
                    dispatch.response_format.as_ref(),
                    &mut rx,
                    &mut pending,
                )
                .await
            };
            crate::gateway_meta::apply(
                resp,
                crate::gateway_meta::Stamp::from_key(
                    ctx.id,
                    &key,
                    route_hdr.as_deref(),
                    Some(target_hdr.as_str()),
                ),
            )
        }
        DispatchResult::Duplicate(resp) => plain(resp),
        DispatchResult::Refused(err) => plain(openai_error(err)),
    }
}

async fn collect_json_response(
    state: &State,
    meta: ResponseMeta,
    output_policies: &[PolicySpec],
    response_format: Option<&ResponseFormat>,
    rx: &mut mpsc::Receiver<StreamMsg>,
    pending: &mut VecDeque<StreamMsg>,
) -> Response {
    let guard = OutputGuardRef {
        db: &state.kernel.db,
        metrics: &state.metrics,
        request_id: meta.request_id,
        app_id: &meta.app_id,
        principal_id: meta.principal_id,
        api_key_id: meta.api_key_id,
        policies: output_policies,
        response_format,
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
            let output_items = build_output_items(&content, &tool_calls);
            let (status, incomplete_details) = completion_status(finish_reason);
            let usage = match (input_tokens, output_tokens) {
                (Some(i), Some(o)) => Some(responses_usage_json(i, o, breakdown)),
                _ => None,
            };
            let route_id = meta.route_id.clone();
            let target_model = meta.target_model.clone();
            let resp_json = meta.to_json(
                status,
                output_items.clone(),
                usage.clone(),
                incomplete_details.clone(),
                None,
            );
            if meta.should_store
                && let Err(err) = commit_response(
                    &state.kernel.db,
                    meta,
                    status,
                    finish_reason,
                    output_items,
                    usage.unwrap_or(Value::Null),
                    incomplete_details,
                )
                .await
            {
                return openai_error(err);
            }
            let mut resp = Json(resp_json).into_response();
            attach_routing_headers(&mut resp, route_id.as_deref(), &target_model);
            resp
        }
        failed => openai_error(collected_failure_error(failed)),
    }
}

fn not_found() -> Response {
    openai_error(ApiError::with_message(Code::NotFound, "Response not found."))
}

fn extract_uuid(id: Result<Path<String>, PathRejection>) -> Option<Uuid> {
    let Ok(Path(raw)) = id else {
        return None;
    };
    parse_response_id(&raw)
}

/// `GET /v1/responses/{id}`: retrieve one persisted response owned by `(app_id, principal_id)`.
pub async fn get(
    AxState(state): AxState<State>,
    _ctx: RequestCtx,
    key: ApiKeyAuth,
    id: Result<Path<String>, PathRejection>,
) -> Response {
    if !key.allows(Operation::ModelGenerate) {
        return openai_error(ApiError::with_message(
            Code::Forbidden,
            "This API key lacks the model.generate scope.",
        ));
    }
    if let Err(e) = require_threads_enabled(&state, &key.app_id, key.principal.id).await {
        return openai_error(e);
    }
    let Some(uuid) = extract_uuid(id) else {
        return not_found();
    };
    match get_response(&state, &key.app_id, key.principal.id, uuid).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => openai_error(e),
    }
}

/// `DELETE /v1/responses/{id}`: self-erasure allowed even when `store_threads` is off.
pub async fn remove(
    AxState(state): AxState<State>,
    _ctx: RequestCtx,
    key: ApiKeyAuth,
    id: Result<Path<String>, PathRejection>,
) -> Response {
    if !key.allows(Operation::ModelGenerate) {
        return openai_error(ApiError::with_message(
            Code::Forbidden,
            "This API key lacks the model.generate scope.",
        ));
    }
    if let Err(e) = gateway_dispatch::check_app_access(&state, &key).await {
        return openai_error(e);
    }
    let Some(uuid) = extract_uuid(id) else {
        return not_found();
    };
    match delete_response(&state, &key.app_id, key.principal.id, uuid).await {
        Ok(true) => Json(json!({ "id": format_response_id(uuid), "object": "response", "deleted": true }))
            .into_response(),
        Ok(false) => not_found(),
        Err(e) => openai_error(e),
    }
}
