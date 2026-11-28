//! OpenAI-compatible `/v1/chat/completions` handler (JSON, prompt rendering, and guardrails).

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

use super::{
    openai_error,
    stream::{StreamParams, error_from_stream_code, map_finish_reason, stream_chat_response},
};
use crate::{
    accounting::chat_tokens,
    capabilities,
    generate::{self, StreamMsg},
    guardrails::{
        engine::EvalStage,
        runtime::{OutputVerdict, evaluate_input, evaluate_output, load_policies},
    },
    model::{GenerateRequest, Message, Role},
    paid::{self, Spec},
    prompts::runtime::{RenderedPrompt, load_and_render, parse_prompt_header},
    requests::{self, Ask},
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

    let ask = Ask {
        ctx: &ctx,
        app: &key.app_id,
        principal: key.principal.id,
        resource: &parsed.model,
        op: Operation::ModelGenerate,
        api_key_id: Some(key.id),
        key_monthly_budget_micros: key.monthly_budget_micros,
    };
    let input_hash_bytes =
        match serde_json::to_vec(&(&parsed.model, &parsed.system, &parsed.messages, parsed.max_tokens)) {
            Ok(b) => b,
            Err(e) => {
                return openai_error(requests::refused(&state.kernel.db, &ask, ApiError::internal(e)).await);
            }
        };
    let spec = Spec {
        resource: ask.resource,
        op: Operation::ModelGenerate,
        input_hash: sha256_hex(input_hash_bytes),
        input_tokens: chat_tokens(
            parsed
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .chain(parsed.system.as_deref()),
        ),
        max_tokens: parsed.max_tokens,
    };
    let max_tokens = parsed.max_tokens;
    let check =
        |m: &crate::config::ModelConfig, shape| capabilities::check_generate(m, shape, None, max_tokens);
    let (paid, _) = match paid::admit_with_optional_key(&state, &ask, &headers, spec, check).await {
        Ok(v) => v,
        Err(e) => return openai_error(requests::refused(&state.kernel.db, &ask, e).await),
    };
    let ticket = match paid.ticket(&state.kernel.db, ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return *duplicate,
    };
    let req = GenerateRequest {
        model: parsed.model.clone(),
        system: parsed.system,
        messages: parsed.messages,
        max_tokens: parsed.max_tokens,
        request_hash: ticket.request_hash.clone(),
        response_schema: None,
        provider_options: None,
    };
    let req_id = ticket.request_id;
    let cmpl_id = format!("chatcmpl-{}", req_id.simple());
    let created = time::OffsetDateTime::now_utc().unix_timestamp();

    let output_policies = if parsed.stream {
        match load_policies(&state.kernel.db, Some(&key.app_id), EvalStage::Output).await {
            Ok(p) => p,
            Err(e) => {
                paid::release(&state.kernel.db, req_id, e.code, e.code.as_str()).await;
                return openai_error(e);
            }
        }
    } else {
        Vec::new()
    };

    let (tx, mut rx) = mpsc::channel::<StreamMsg>(if parsed.stream { generate::BUFFER } else { 64 });
    state
        .tracker
        .spawn(generate::own_stream(state.clone(), ticket, req, json!({}), tx));

    if parsed.stream {
        return stream_chat_response(StreamParams {
            rx,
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
        });
    }

    let mut content = String::new();
    let mut input_tokens = 0i64;
    let mut output_tokens = 0i64;
    while let Some(msg) = rx.recv().await {
        match msg {
            StreamMsg::Start(_) => {}
            StreamMsg::Delta(text) => content.push_str(&text),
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
                let checked = match evaluate_output(
                    &state.kernel.db,
                    req_id,
                    &key.app_id,
                    key.principal.id,
                    Some(key.id),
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
                let finish_reason = map_finish_reason(fr);
                return Json(json!({
                    "id": cmpl_id,
                    "object": "chat.completion",
                    "created": created,
                    "model": parsed.model,
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": checked },
                        "finish_reason": finish_reason,
                    }],
                    "usage": {
                        "prompt_tokens": input_tokens,
                        "completion_tokens": output_tokens,
                        "total_tokens": input_tokens + output_tokens,
                    }
                }))
                .into_response();
            }
            StreamMsg::Error { code } => return openai_error(error_from_stream_code(code)),
        }
    }
    openai_error(ApiError::new(Code::UpstreamFailed))
}
