//! OpenAI-compatible `/v1/chat/completions` handler (JSON and SSE streaming).

use std::{collections::VecDeque, convert::Infallible, time::Duration};

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::{HeaderMap, HeaderValue},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use kernel::{
    ApiError, ApiResult, Code, api_key::ApiKeyAuth, authz::Operation, context::RequestCtx, id::is_valid_id,
    sha256_hex,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;

use super::openai_error;
use crate::{
    accounting::chat_tokens,
    capabilities,
    generate::{self, StreamMsg},
    model::{GenerateRequest, Message, Role},
    paid::{self, Spec},
    requests::{self, Ask},
    state::State,
};

#[derive(Deserialize)]
struct ChatCompletionBody {
    model: String,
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

fn parse_chat_body(state: &State, body: &[u8]) -> ApiResult<ParsedChat> {
    let raw: ChatCompletionBody = serde_json::from_slice(body)
        .map_err(|_| ApiError::validation("Invalid JSON body for chat completions."))?;
    if !is_valid_id(&raw.model) {
        return Err(ApiError::validation("Invalid model resource id.").field("model"));
    }
    if raw.n.is_some_and(|n| n != 1) {
        return Err(ApiError::validation("Only n=1 is supported.").field("n"));
    }
    let limits = &state.kernel.config.limits;
    let max_tokens = raw
        .max_completion_tokens
        .or(raw.max_tokens)
        .unwrap_or_else(|| limits.model_max_output_tokens.min(1024));
    if max_tokens == 0 || max_tokens > limits.model_max_output_tokens {
        return Err(ApiError::validation(format!(
            "max_tokens must be between 1 and {}.",
            limits.model_max_output_tokens
        ))
        .field("max_tokens"));
    }

    let mut sys_parts = Vec::new();
    let mut messages = Vec::new();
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
        model: raw.model,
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
    let parsed = match parse_chat_body(&state, &body) {
        Ok(p) => p,
        Err(e) => return openai_error(e),
    };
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
    let cmpl_id = format!("chatcmpl-{}", ticket.request_id.simple());
    let created = time::OffsetDateTime::now_utc().unix_timestamp();

    let (tx, mut rx) = mpsc::channel::<StreamMsg>(if parsed.stream { generate::BUFFER } else { 64 });
    state
        .tracker
        .spawn(generate::own_stream(state.clone(), ticket, req, json!({}), tx));

    if parsed.stream {
        return stream_chat_response(rx, cmpl_id, parsed.model, created, parsed.include_usage);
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
                let finish_reason = map_finish_reason(fr);
                return Json(json!({
                    "id": cmpl_id,
                    "object": "chat.completion",
                    "created": created,
                    "model": parsed.model,
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": content },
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

fn map_finish_reason(r: Option<&'static str>) -> &'static str {
    match r {
        Some("tool_use") => "tool_calls",
        Some(other) => other,
        None => "stop",
    }
}

fn error_from_stream_code(code: &str) -> ApiError {
    match code {
        "overloaded" => ApiError::new(Code::Overloaded),
        "unavailable" => ApiError::new(Code::Unavailable),
        _ => ApiError::new(Code::UpstreamFailed),
    }
}

struct StreamFold {
    rx: mpsc::Receiver<StreamMsg>,
    queue: VecDeque<Event>,
    id: String,
    model: String,
    created: i64,
    include_usage: bool,
    role_sent: bool,
    finished: bool,
    input_tokens: i64,
    output_tokens: i64,
}

fn chunk_event(id: &str, model: &str, created: i64, delta: serde_json::Value, finish: Option<&str>) -> Event {
    Event::default().data(
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish,
            }]
        })
        .to_string(),
    )
}

fn stream_chat_response(
    rx: mpsc::Receiver<StreamMsg>,
    id: String,
    model: String,
    created: i64,
    include_usage: bool,
) -> Response {
    let init = StreamFold {
        rx,
        queue: VecDeque::new(),
        id,
        model,
        created,
        include_usage,
        role_sent: false,
        finished: false,
        input_tokens: 0,
        output_tokens: 0,
    };
    let stream = futures::stream::unfold(init, |mut st| async move {
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return Some((Ok::<_, Infallible>(ev), st));
            }
            if st.finished {
                return None;
            }
            let msg = st.rx.recv().await?;
            match msg {
                StreamMsg::Start(_) => {}
                StreamMsg::Delta(text) => {
                    if !st.role_sent {
                        st.role_sent = true;
                        st.queue.push_back(chunk_event(
                            &st.id,
                            &st.model,
                            st.created,
                            json!({ "role": "assistant", "content": "" }),
                            None,
                        ));
                    }
                    st.queue.push_back(chunk_event(
                        &st.id,
                        &st.model,
                        st.created,
                        json!({ "content": text }),
                        None,
                    ));
                }
                StreamMsg::Usage {
                    input_tokens,
                    output_tokens,
                    ..
                } => {
                    st.input_tokens = input_tokens.unwrap_or(0);
                    st.output_tokens = output_tokens.unwrap_or(0);
                }
                StreamMsg::Done { finish_reason, .. } => {
                    if !st.role_sent {
                        st.role_sent = true;
                        st.queue.push_back(chunk_event(
                            &st.id,
                            &st.model,
                            st.created,
                            json!({ "role": "assistant", "content": "" }),
                            None,
                        ));
                    }
                    st.queue.push_back(chunk_event(
                        &st.id,
                        &st.model,
                        st.created,
                        json!({}),
                        Some(map_finish_reason(finish_reason)),
                    ));
                    if st.include_usage {
                        st.queue.push_back(
                            Event::default().data(
                                json!({
                                    "id": st.id,
                                    "object": "chat.completion.chunk",
                                    "created": st.created,
                                    "model": st.model,
                                    "choices": [],
                                    "usage": {
                                        "prompt_tokens": st.input_tokens,
                                        "completion_tokens": st.output_tokens,
                                        "total_tokens": st.input_tokens + st.output_tokens,
                                    }
                                })
                                .to_string(),
                            ),
                        );
                    }
                    st.queue.push_back(Event::default().data("[DONE]"));
                    st.finished = true;
                }
                StreamMsg::Error { code } => {
                    st.queue.push_back(
                        Event::default().data(
                            json!({
                                "error": {
                                    "message": "Generation failed.",
                                    "type": "upstream_error",
                                    "param": null,
                                    "code": code,
                                }
                            })
                            .to_string(),
                        ),
                    );
                    st.queue.push_back(Event::default().data("[DONE]"));
                    st.finished = true;
                }
            }
        }
    });
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
        .into_response();
    let h = resp.headers_mut();
    h.insert("cache-control", HeaderValue::from_static("no-store"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}
