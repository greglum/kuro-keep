//! OpenAI-compatible `/v1/chat/completions` handler (JSON, prompt rendering, guardrails, and failover routing).

use std::collections::VecDeque;

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult, Code, api_key::ApiKeyAuth, authz::Operation, context::RequestCtx, id::is_valid_id,
    sha256_hex,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    openai_error,
    stream::{
        StreamParams, attach_routing_headers, error_from_stream_code, map_finish_reason, stream_chat_response,
    },
};
use crate::{
    accounting::chat_tokens,
    capabilities,
    config::ResourceConfig,
    generate::{self, StreamMsg},
    guardrails::{
        engine::{EvalStage, PolicySpec},
        runtime::{
            MAX_BUFFERED_OUTPUT_BYTES, OutputVerdict, evaluate_input, evaluate_output_with_policies,
            load_policies,
        },
    },
    model::{GenerateRequest, Message, Role},
    paid::{self, Spec},
    prompts::runtime::{RenderedPrompt, load_and_render},
    requests::{self, Ask},
    routing,
    state::State,
};

#[derive(Deserialize)]
struct ChatCompletionBody {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    messages: Vec<OpenAiMessage>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    max_completion_tokens: Option<u32>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    stream_options: Option<StreamOptions>,
    #[serde(default)]
    n: Option<u32>,
    #[serde(default)]
    kurogate: Option<KuroGateExt>,
}

#[derive(Deserialize)]
struct KuroGateExt {
    prompt_id: String,
    #[serde(default)]
    prompt_version: Option<i32>,
    #[serde(default)]
    variables: Map<String, Value>,
}

#[derive(Deserialize)]
struct StreamOptions {
    #[serde(default)]
    include_usage: bool,
}

#[derive(Deserialize)]
struct OpenAiMessage {
    role: String,
    content: OpenAiContent,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OpenAiContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Deserialize)]
struct ContentPart {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
}

fn extract_text(content: OpenAiContent) -> ApiResult<String> {
    match content {
        OpenAiContent::Text(s) => Ok(s),
        OpenAiContent::Parts(parts) => {
            let mut out = String::new();
            for p in parts {
                if p.kind != "text" {
                    return Err(
                        ApiError::validation("Only text message content parts are supported.")
                            .field("/messages"),
                    );
                }
                if let Some(t) = p.text {
                    if !out.is_empty() && !t.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&t);
                }
            }
            Ok(out)
        }
    }
}

struct ParsedChat {
    model: String,
    system: Option<String>,
    messages: Vec<Message>,
    max_tokens: u32,
    stream: bool,
    include_usage: bool,
}

/// Parse optional `x-kurogate-prompt: <id>[@<version>]` gateway header.
fn parse_prompt_header(headers: &HeaderMap) -> ApiResult<Option<(String, Option<i32>)>> {
    let Some(raw) = headers.get("x-kurogate-prompt") else {
        return Ok(None);
    };
    let s = raw
        .to_str()
        .map_err(|_| ApiError::validation("x-kurogate-prompt must be ASCII.").field("x-kurogate-prompt"))?
        .trim();
    if s.is_empty() {
        return Ok(None);
    }
    if let Some((id, ver)) = s.split_once('@') {
        let parsed_ver: i32 = ver.parse().map_err(|_| {
            ApiError::validation("Invalid version in x-kurogate-prompt.").field("x-kurogate-prompt")
        })?;
        Ok(Some((id.to_owned(), Some(parsed_ver))))
    } else {
        Ok(Some((s.to_owned(), None)))
    }
}

async fn resolve_prompt(
    state: &State,
    app_id: &str,
    headers: &HeaderMap,
    ext: Option<KuroGateExt>,
) -> ApiResult<Option<RenderedPrompt>> {
    let target = match ext {
        Some(k) => Some((k.prompt_id, k.prompt_version, k.variables)),
        None => parse_prompt_header(headers)?.map(|(id, ver)| (id, ver, Map::new())),
    };
    let Some((id, ver, vars)) = target else {
        return Ok(None);
    };
    let max_chars = state.kernel.config.limits.model_max_input_chars;
    Ok(Some(
        load_and_render(&state.kernel.db, Some(app_id), &id, ver, &vars, max_chars).await?,
    ))
}

async fn parse_and_prepare(
    state: &State,
    app_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<ParsedChat> {
    let raw: ChatCompletionBody = serde_json::from_slice(body)
        .map_err(|_| ApiError::validation("Invalid JSON body for chat completions."))?;
    if raw.n.is_some_and(|n| n != 1) {
        return Err(ApiError::validation("Only n=1 is supported.").field("n"));
    }
    let rendered = resolve_prompt(state, app_id, headers, raw.kurogate).await?;
    let (prompt_sys, prompt_usr, default_model, default_max) = match rendered {
        Some(p) => (p.system, p.user, p.default_model, p.default_max_tokens),
        None => (None, None, None, None),
    };

    let model = raw
        .model
        .filter(|m| !m.trim().is_empty())
        .or(default_model)
        .ok_or_else(|| ApiError::validation("model is required.").field("model"))?;
    if !is_valid_id(&model) {
        return Err(ApiError::validation("Invalid model resource id.").field("model"));
    }

    let limits = &state.kernel.config.limits;
    let max_tokens = raw
        .max_completion_tokens
        .or(raw.max_tokens)
        .or(default_max)
        .unwrap_or_else(|| limits.model_max_output_tokens.min(1024));
    if max_tokens == 0 || max_tokens > limits.model_max_output_tokens {
        return Err(ApiError::validation(format!(
            "max_tokens must be between 1 and {}.",
            limits.model_max_output_tokens
        ))
        .field("max_tokens"));
    }

    let mut sys_parts: Vec<String> = prompt_sys.into_iter().collect();
    let mut messages: Vec<Message> = prompt_usr
        .map(|content| Message {
            role: Role::User,
            content,
        })
        .into_iter()
        .collect();
    for m in raw.messages {
        let text = extract_text(m.content)?;
        match m.role.as_str() {
            "system" | "developer" => sys_parts.push(text),
            "user" => messages.push(Message {
                role: Role::User,
                content: text,
            }),
            "assistant" => messages.push(Message {
                role: Role::Assistant,
                content: text,
            }),
            _ => {
                return Err(ApiError::validation(
                    "Unsupported message role; use system, developer, user, or assistant.",
                )
                .field("messages"));
            }
        }
    }
    if messages.is_empty() || messages.len() > kernel::config::MODEL_MAX_ITEMS {
        return Err(ApiError::validation(format!(
            "Send 1 to {} non-system messages.",
            kernel::config::MODEL_MAX_ITEMS
        ))
        .field("messages"));
    }
    let system = (!sys_parts.is_empty()).then(|| sys_parts.join("\n\n"));
    let chars: usize = messages.iter().map(|m| m.content.chars().count()).sum::<usize>()
        + system.as_ref().map_or(0, |s| s.chars().count());
    if chars > limits.model_max_input_chars {
        return Err(ApiError::validation(format!(
            "Keep message text within {} characters total.",
            limits.model_max_input_chars
        ))
        .field("messages"));
    }
    Ok(ParsedChat {
        model,
        system,
        messages,
        max_tokens,
        stream: raw.stream,
        include_usage: raw.stream_options.is_some_and(|o| o.include_usage),
    })
}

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

#[allow(clippy::too_many_arguments)]
async fn try_target(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    headers: &HeaderMap,
    parsed: &ParsedChat,
    raw_input_hash: &str,
    target_model: &str,
    route_scope: Option<&str>,
    failover_from: Option<Uuid>,
) -> DispatchOutcome {
    let ask = Ask {
        ctx,
        app: &key.app_id,
        principal: key.principal.id,
        resource: target_model,
        op: Operation::ModelGenerate,
        api_key_id: Some(key.id),
        key_monthly_budget_micros: key.monthly_budget_micros,
        key_tpm_limit: key.tpm_limit,
    };
    let spec = Spec {
        resource: target_model,
        op: Operation::ModelGenerate,
        input_hash: raw_input_hash.to_owned(),
        input_tokens: chat_tokens(
            parsed
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .chain(parsed.system.as_deref()),
        ),
        max_tokens: parsed.max_tokens,
        idempotency_scope: route_scope,
        failover_from,
    };
    let max_tokens = parsed.max_tokens;
    let check =
        |m: &crate::config::ModelConfig, shape| capabilities::check_generate(m, shape, None, max_tokens);
    let (paid, admitted) = match paid::admit_with_optional_key(state, &ask, headers, spec, check).await {
        Ok(v) => v,
        Err(e) => {
            let retryable = matches!(e.code, Code::Unavailable | Code::Overloaded);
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
    let ticket = match paid.ticket(&state.kernel.db, ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return DispatchOutcome::Duplicate(*duplicate),
    };
    let upstream_model = match &admitted.config {
        ResourceConfig::Model(m) => m.generate.as_ref().map(|g| g.model.clone()).unwrap_or_default(),
        _ => target_model.to_owned(),
    };
    let req = GenerateRequest {
        model: upstream_model,
        system: parsed.system.clone(),
        messages: parsed.messages.clone(),
        max_tokens: parsed.max_tokens,
        request_hash: ticket.request_hash.clone(),
        response_schema: None,
        provider_options: None,
    };
    let req_id = ticket.request_id;
    let (tx, mut rx) = mpsc::channel::<StreamMsg>(if parsed.stream { generate::BUFFER } else { 64 });
    state
        .tracker
        .spawn(generate::own_stream(state.clone(), ticket, req, json!({}), tx));

    let mut pending = VecDeque::new();
    while let Some(msg) = rx.recv().await {
        match &msg {
            StreamMsg::Start(_) => {}
            StreamMsg::Usage { .. } => pending.push_back(msg),
            StreamMsg::Delta(_) | StreamMsg::Done { .. } => {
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
    let mut parsed = match parse_and_prepare(&state, &key.app_id, &headers, &body).await {
        Ok(p) => p,
        Err(e) => return openai_error(e),
    };
    // Fingerprint the original request before input guardrails redact fields, so two distinct
    // bodies that redact to the same placeholder still trigger 409 idempotency conflict.
    let raw_input_hash =
        match serde_json::to_vec(&(&parsed.model, &parsed.system, &parsed.messages, parsed.max_tokens)) {
            Ok(b) => sha256_hex(b),
            Err(e) => return openai_error(ApiError::internal(e)),
        };
    if let Err(e) = evaluate_input(
        &state.kernel.db,
        ctx.id,
        &key.app_id,
        key.principal.id,
        Some(key.id),
        &mut parsed.system,
        &mut parsed.messages,
    )
    .await
    {
        return openai_error(e);
    }

    let plan = match routing::runtime::resolve_candidates(&state.kernel.db, &key.app_id, &parsed.model).await
    {
        Ok(p) => p,
        Err(e) => return openai_error(e),
    };
    let output_policies = match load_policies(&state.kernel.db, Some(&key.app_id), EvalStage::Output).await {
        Ok(p) => p,
        Err(e) => return openai_error(e),
    };
    let route_scope = plan.route_id.as_deref().map(|r| format!("route:{r}"));

    let mut last_err: Option<Response> = None;
    let mut failover_from: Option<Uuid> = None;
    for (idx, target_model) in plan.targets.iter().enumerate() {
        let attempt_ctx = if idx == 0 {
            ctx.clone()
        } else {
            RequestCtx {
                id: Uuid::now_v7(),
                origin: ctx.origin.clone(),
                client_ip: ctx.client_ip,
            }
        };
        match try_target(
            &state,
            &attempt_ctx,
            &key,
            &headers,
            &parsed,
            &raw_input_hash,
            target_model,
            route_scope.as_deref(),
            failover_from,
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
    rx: &mut mpsc::Receiver<StreamMsg>,
    pending: &mut VecDeque<StreamMsg>,
) -> Response {
    let mut content = String::new();
    let mut input_tokens = 0i64;
    let mut output_tokens = 0i64;
    loop {
        let next_msg = match pending.pop_front() {
            Some(m) => Some(m),
            None => rx.recv().await,
        };
        let Some(msg) = next_msg else {
            return openai_error(ApiError::new(Code::UpstreamFailed));
        };
        match msg {
            StreamMsg::Start(_) => {}
            StreamMsg::Delta(text) => {
                if !output_policies.is_empty()
                    && content.len().saturating_add(text.len()) > MAX_BUFFERED_OUTPUT_BYTES
                {
                    return openai_error(
                        ApiError::with_message(
                            Code::ValidationFailed,
                            "Response exceeded guardrail buffer limit.",
                        )
                        .field("guardrail"),
                    );
                }
                content.push_str(&text);
            }
            StreamMsg::Usage {
                input_tokens: i,
                output_tokens: o,
                ..
            } => {
                input_tokens = i.unwrap_or(0);
                output_tokens = o.unwrap_or(0);
            }
            StreamMsg::Done {
                finish_reason: fr, ..
            } => {
                let checked = match evaluate_output_with_policies(
                    &state.kernel.db,
                    req_id,
                    &key.app_id,
                    key.principal.id,
                    Some(key.id),
                    output_policies,
                    &content,
                )
                .await
                {
                    Ok(OutputVerdict::Allow(safe)) => safe,
                    Ok(OutputVerdict::Block(msg)) => {
                        return openai_error(
                            ApiError::with_message(Code::ValidationFailed, msg).field("guardrail"),
                        );
                    }
                    Err(e) => return openai_error(e),
                };
                let mut resp = Json(json!({
                    "id": cmpl_id,
                    "object": "chat.completion",
                    "created": created,
                    "model": public_model,
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": checked },
                        "finish_reason": map_finish_reason(fr),
                    }],
                    "usage": {
                        "prompt_tokens": input_tokens,
                        "completion_tokens": output_tokens,
                        "total_tokens": input_tokens + output_tokens,
                    }
                }))
                .into_response();
                attach_routing_headers(&mut resp, route_id, target_model);
                return resp;
            }
            StreamMsg::Error { code, .. } => return openai_error(error_from_stream_code(code)),
        }
    }
}
