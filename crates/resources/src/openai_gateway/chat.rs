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
    parse::{ParsedChat, parse_and_prepare},
    stream::{
        StreamParams, attach_routing_headers, error_from_stream_code, map_finish_reason, openai_usage_json,
        stream_chat_response,
    },
    tools::openai_tool_calls_json,
};
use crate::{
    capabilities, generate,
    guardrails::{
        engine::{EvalStage, PolicySpec},
        output::{CollectedOutput, OutputGuardRef, collect_guarded_stream},
        prepared::{PendingInputHits, check_duplicate_admitted, prepare_or_recheck_parts},
        runtime::load_policies,
    },
    model::StreamMsg,
    paid::{self, Spec},
    requests::{self, Ask},
    routing,
    state::State,
};

enum DispatchOutcome {
    Ready {
        rx: mpsc::Receiver<StreamMsg>,
        pending: VecDeque<StreamMsg>,
        req_id: Uuid,
    },
    Retry {
        resp: Response,
        released_req_id: Option<Uuid>,
    },
    Duplicate(Response),
}

struct TargetParams<'a> {
    ctx: &'a RequestCtx,
    key: &'a ApiKeyAuth,
    headers: &'a HeaderMap,
    parsed: &'a ParsedChat,
    raw_input_hash: &'a str,
    target_model: &'a str,
    route_scope: Option<&'a str>,
    failover_from: Option<Uuid>,
    idem_key: Option<&'a crate::accounting::IdemKey>,
}

async fn try_target(
    state: &State,
    p: TargetParams<'_>,
    pending_hits: &mut Option<PendingInputHits>,
) -> DispatchOutcome {
    let ask = Ask {
        ctx: p.ctx,
        app: &p.key.app_id,
        principal: p.key.principal.id,
        resource: p.target_model,
        op: Operation::ModelGenerate,
        api_key_id: Some(p.key.id),
        key_monthly_budget_micros: p.key.monthly_budget_micros,
        key_tpm_limit: p.key.tpm_limit,
    };
    let spec = Spec {
        resource: p.target_model,
        op: Operation::ModelGenerate,
        input_hash: p.raw_input_hash.to_owned(),
        input_tokens: p.parsed.estimated_input_tokens(),
        max_tokens: p.parsed.max_tokens,
        idempotency_scope: p.route_scope,
        failover_from: p.failover_from,
        pending_hits: pending_hits.as_ref(),
    };
    let max_tokens = p.parsed.max_tokens;
    let check = |m: &crate::config::ModelConfig, shape: capabilities::Shape| {
        shape.check_tools(
            &p.parsed.messages,
            &p.parsed.tools,
            p.parsed.tool_choice.as_ref(),
            p.parsed.parallel_tool_calls,
            p.parsed.has_tool_history(),
        )?;
        capabilities::checks::check_response_format(shape, p.parsed.response_format.as_ref())?;
        capabilities::check_generate(m, shape, None, max_tokens)
    };
    let admit_res = match p.idem_key {
        Some(k) => paid::admit_with_key(state, &ask, k, spec, check).await,
        None => paid::admit_with_optional_key(state, &ask, p.headers, spec, check).await,
    };
    let (paid, admitted) = match admit_res {
        Ok(v) => v,
        Err(e) => {
            // Capability mismatches fail before any reservation or upstream dispatch; on a route
            // alias, fall through to the next authorized target that supports the requested options.
            let retryable = matches!(e.code, Code::Unavailable | Code::Overloaded)
                || (p.route_scope.is_some() && e.code == Code::UnsupportedCapability);
            let resp = openai_error(requests::refused(&state.kernel.db, &ask, e).await);
            return if retryable {
                DispatchOutcome::Retry {
                    resp,
                    released_req_id: None,
                }
            } else {
                DispatchOutcome::Duplicate(resp)
            };
        }
    };
    let ticket = match paid.ticket(&state.kernel.db, p.ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return DispatchOutcome::Duplicate(*duplicate),
    };
    // Hits were committed atomically in the reservation tx above; clear before spawning so a
    // post-ticket no-charge retry onto a fallback target does not double-record them.
    *pending_hits = None;
    let req_id = ticket.request_id;
    let (_, mut rx) = generate::spawn_model_stream(
        state,
        ticket,
        &admitted.config,
        p.target_model,
        p.parsed.system.clone(),
        p.parsed.messages.clone(),
        p.parsed.max_tokens,
        None,
        crate::model::tools::ToolParams {
            tools: p.parsed.tools.clone(),
            tool_choice: p.parsed.tool_choice.clone(),
            parallel_tool_calls: p.parsed.parallel_tool_calls,
            response_format: p.parsed.response_format.clone(),
        },
        json!({}),
        if p.parsed.stream { generate::BUFFER } else { 64 },
    );

    let mut pending = VecDeque::new();
    while let Some(msg) = rx.recv().await {
        match &msg {
            StreamMsg::Start(_) => {}
            StreamMsg::Usage { .. } => pending.push_back(msg),
            StreamMsg::Delta(_) | StreamMsg::ToolCallDelta(_) | StreamMsg::Done { .. } => {
                pending.push_back(msg);
                return DispatchOutcome::Ready { rx, pending, req_id };
            }
            StreamMsg::Error { code, no_charge } => {
                let resp = openai_error(error_from_stream_code(code));
                return if *no_charge && matches!(*code, "upstream_failed" | "overloaded" | "unavailable") {
                    DispatchOutcome::Retry {
                        resp,
                        released_req_id: Some(req_id),
                    }
                } else {
                    DispatchOutcome::Duplicate(resp)
                };
            }
        }
    }
    DispatchOutcome::Duplicate(openai_error(ApiError::new(Code::UpstreamFailed)))
}

/// `POST /v1/chat/completions`: OpenAI-compatible chat completions (streaming SSE or JSON).
pub async fn chat_completions(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    key: ApiKeyAuth,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !key.allows(Operation::ModelGenerate) {
        return openai_error(ApiError::with_message(
            Code::Forbidden,
            "This API key lacks the model.generate scope.",
        ));
    }
    // Check app membership before parsing prompts so unauthorized principals cannot probe prompts
    // by referencing `x-kurogate-prompt` or `kurogate.prompt_id`.
    match state.kernel.db.acquire().await {
        Ok(mut conn) => match kernel::authz::has_app_access(&mut conn, key.principal.id, &key.app_id).await {
            Ok(true) => {}
            Ok(false) => return openai_error(ApiError::new(Code::Forbidden)),
            Err(e) => return openai_error(e),
        },
        Err(e) => return openai_error(ApiError::from(e)),
    }
    let mut parsed = match parse_and_prepare(&state, &key.app_id, &headers, &body).await {
        Ok(p) => p,
        Err(e) => return openai_error(e),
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
        Ok(b) => sha256_hex(b),
        Err(e) => return openai_error(ApiError::internal(e)),
    };
    // Resolve and authorize candidate targets BEFORE evaluating input guardrails so an
    // unauthorized caller cannot probe policies or accumulate hits/lockouts against an app;
    // paid::admit_with_optional_key still re-authorizes inside its reservation transaction.
    let plan = match routing::runtime::resolve_authorized_candidates(
        &state.kernel.db,
        &key.app_id,
        key.principal.id,
        &parsed.model,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return openai_error(e),
    };
    if plan.targets.is_empty() {
        let ask = Ask {
            ctx: &ctx,
            app: &key.app_id,
            principal: key.principal.id,
            resource: &parsed.model,
            op: Operation::ModelGenerate,
            api_key_id: Some(key.id),
            key_monthly_budget_micros: key.monthly_budget_micros,
            key_tpm_limit: key.tpm_limit,
        };
        return openai_error(requests::refused(&state.kernel.db, &ask, ApiError::new(Code::Forbidden)).await);
    }

    let ask = Ask {
        ctx: &ctx,
        app: &key.app_id,
        principal: key.principal.id,
        resource: &plan.targets[0],
        op: Operation::ModelGenerate,
        api_key_id: Some(key.id),
        key_monthly_budget_micros: key.monthly_budget_micros,
        key_tpm_limit: key.tpm_limit,
    };
    let route_scope = plan.route_id.as_deref().map(|r| format!("route:{r}"));
    let (dup_scope, dup_rev) = match route_scope.as_deref() {
        Some(scope) => (scope, 0),
        None => (plan.targets[0].as_str(), plan.primary_revision.unwrap_or(0)),
    };
    let idem_key = if headers.contains_key("idempotency-key") {
        match paid::key(&state, &headers) {
            Ok(k) => Some(k),
            Err(e) => return openai_error(requests::refused(&state.kernel.db, &ask, e).await),
        }
    } else {
        None
    };
    let expected_hash = idem_key.as_ref().map(|k| {
        crate::accounting::request_hash(
            k,
            Operation::ModelGenerate.as_str(),
            &raw_input_hash,
            dup_scope,
            dup_rev,
        )
    });
    if let (Some(k), Some(eh)) = (&idem_key, expected_hash.as_deref()) {
        match check_duplicate_admitted(&state.kernel.db, &ask, k, eh).await {
            Ok(Some(dup)) => return dup,
            Ok(None) => {}
            Err(e) => return openai_error(requests::refused(&state.kernel.db, &ask, e).await),
        }
    }

    let mut pending_hits = match prepare_or_recheck_parts(
        &state.kernel.db,
        &ask,
        idem_key.as_ref().zip(expected_hash.as_deref()),
        &mut parsed.system,
        &mut parsed.messages,
        &mut parsed.tools,
        parsed.response_format.as_mut(),
    )
    .await
    {
        Ok(Ok(p)) => Some(p),
        Ok(Err(dup)) => return dup,
        Err(e) => return openai_error(requests::refused(&state.kernel.db, &ask, e).await),
    };
    let limits = &state.kernel.config.limits;
    match parsed.total_chars(limits.model_max_input_chars) {
        Ok(chars) if chars <= limits.model_max_input_chars => {}
        Ok(_) => {
            return openai_error(
                requests::refused(
                    &state.kernel.db,
                    &ask,
                    ApiError::validation(format!(
                        "Keep message and schema text within {} characters total.",
                        limits.model_max_input_chars
                    ))
                    .field("messages"),
                )
                .await,
            );
        }
        Err(e) => return openai_error(requests::refused(&state.kernel.db, &ask, e).await),
    }

    let output_policies = match load_policies(&state.kernel.db, Some(&key.app_id), EvalStage::Output).await {
        Ok(p) => p,
        Err(e) => return openai_error(e),
    };

    let mut last_err: Option<Response> = None;
    let mut failover_from: Option<Uuid> = None;
    for (idx, target_model) in plan.targets.iter().enumerate() {
        let attempt_ctx = if idx == 0 {
            ctx.clone()
        } else {
            RequestCtx {
                id: Uuid::now_v7(),
                origin: ctx.origin.clone(),
                preview_label: ctx.preview_label.clone(),
                client_ip: ctx.client_ip,
            }
        };
        match try_target(
            &state,
            TargetParams {
                ctx: &attempt_ctx,
                key: &key,
                headers: &headers,
                parsed: &parsed,
                raw_input_hash: &raw_input_hash,
                target_model,
                route_scope: route_scope.as_deref(),
                failover_from,
                idem_key: idem_key.as_ref(),
            },
            &mut pending_hits,
        )
        .await
        {
            DispatchOutcome::Ready {
                mut rx,
                mut pending,
                req_id,
            } => {
                let cmpl_id = format!("chatcmpl-{}", req_id.simple());
                let created = time::OffsetDateTime::now_utc().unix_timestamp();

                if parsed.stream {
                    return stream_chat_response(StreamParams {
                        rx,
                        pending,
                        id: cmpl_id,
                        model: parsed.model,
                        created,
                        include_usage: parsed.include_usage,
                        db: state.kernel.db.clone(),
                        request_id: req_id,
                        app_id: key.app_id,
                        principal_id: key.principal.id,
                        api_key_id: Some(key.id),
                        output_policies,
                        response_format: parsed.response_format,
                        route_id: plan.route_id,
                        target_model: target_model.clone(),
                    });
                }

                return collect_json_response(
                    &state,
                    &key,
                    &parsed.model,
                    plan.route_id.as_deref(),
                    target_model,
                    req_id,
                    cmpl_id,
                    created,
                    &output_policies,
                    parsed.response_format.as_ref(),
                    &mut rx,
                    &mut pending,
                )
                .await;
            }
            DispatchOutcome::Duplicate(resp) => return resp,
            DispatchOutcome::Retry {
                resp,
                released_req_id,
            } => {
                if let Some(id) = released_req_id {
                    failover_from = Some(id);
                }
                last_err = Some(resp);
            }
        }
    }
    last_err.unwrap_or_else(|| openai_error(ApiError::new(Code::UpstreamFailed)))
}

#[allow(clippy::too_many_arguments)]
async fn collect_json_response(
    state: &State,
    key: &ApiKeyAuth,
    public_model: &str,
    route_id: Option<&str>,
    target_model: &str,
    req_id: Uuid,
    cmpl_id: String,
    created: i64,
    output_policies: &[PolicySpec],
    response_format: Option<&crate::model::ResponseFormat>,
    rx: &mut mpsc::Receiver<StreamMsg>,
    pending: &mut VecDeque<StreamMsg>,
) -> Response {
    let guard = OutputGuardRef {
        db: &state.kernel.db,
        request_id: req_id,
        app_id: &key.app_id,
        principal_id: key.principal.id,
        api_key_id: Some(key.id),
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
            let mut resp = Json(json!({
                "id": cmpl_id,
                "object": "chat.completion",
                "created": created,
                "model": public_model,
                "choices": [{
                    "index": 0,
                    "message": message,
                    "finish_reason": mapped_finish,
                }],
                "usage": openai_usage_json(input_tokens, output_tokens, breakdown),
            }))
            .into_response();
            attach_routing_headers(&mut resp, route_id, target_model);
            resp
        }
        CollectedOutput::Blocked(msg) => {
            openai_error(ApiError::with_message(Code::ValidationFailed, msg).field("guardrail"))
        }
        CollectedOutput::BufferLimitExceeded => openai_error(
            ApiError::with_message(
                Code::ValidationFailed,
                "Response exceeded guardrail buffer limit.",
            )
            .field("guardrail"),
        ),
        CollectedOutput::GuardrailError(e) => openai_error(e),
        CollectedOutput::StreamError(code) => openai_error(error_from_stream_code(code)),
        CollectedOutput::UnexpectedEof => openai_error(ApiError::new(Code::UpstreamFailed)),
    }
}
