//! Request body parsing, prompt registry resolution, and tool/message validation for
//! `/v1/chat/completions`.

use axum::http::HeaderMap;
use kernel::{ApiError, ApiResult, id::is_valid_id};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::tools::{
    OpenAiTool, OpenAiToolCall, ToolPairingValidator, parse_assistant_tool_calls, parse_tools_and_choice,
};
use crate::{
    accounting::chat_input_tokens,
    model::{Message, ResponseFormat, ResponseSchema, Role, ToolChoice, ToolDefinition},
    prompts::runtime::{RenderedPrompt, load_and_render},
    state::State,
};

const MAX_RESPONSE_SCHEMA_DESC_CHARS: usize = 500;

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
    tools: Option<Vec<OpenAiTool>>,
    #[serde(default)]
    tool_choice: Option<Value>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    response_format: Option<OpenAiResponseFormat>,
    #[serde(default)]
    kurogate: Option<KuroGateExt>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum OpenAiResponseFormat {
    Text {},
    JsonObject {},
    JsonSchema { json_schema: OpenAiJsonSchema },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenAiJsonSchema {
    name: String,
    #[serde(default)]
    description: Option<String>,
    schema: Value,
    #[serde(default)]
    strict: Option<bool>,
}

fn parse_response_format(raw: Option<OpenAiResponseFormat>) -> ApiResult<(Option<ResponseFormat>, usize)> {
    let Some(raw) = raw else {
        return Ok((None, 0));
    };
    match raw {
        OpenAiResponseFormat::Text {} => Ok((None, 0)),
        OpenAiResponseFormat::JsonObject {} => Ok((Some(ResponseFormat::JsonObject), 0)),
        OpenAiResponseFormat::JsonSchema { json_schema } => {
            if !crate::model::tools::is_valid_tool_name(&json_schema.name) {
                return Err(ApiError::validation(
                    "response_format.json_schema.name must be 1 to 64 ASCII letters, digits, '_' or '-'.",
                )
                .field("response_format"));
            }
            if let Some(desc) = &json_schema.description
                && (desc.chars().count() > MAX_RESPONSE_SCHEMA_DESC_CHARS
                    || desc.chars().any(char::is_control))
            {
                return Err(ApiError::validation(format!(
                    "response_format.json_schema.description must be at most {MAX_RESPONSE_SCHEMA_DESC_CHARS} non-control characters."
                ))
                .field("response_format"));
            }
            if json_schema.schema.get("type").and_then(Value::as_str) != Some("object") {
                return Err(ApiError::validation(
                    "response_format.json_schema.schema must declare a top-level object type.",
                )
                .field("response_format"));
            }
            if let Err(msg) = crate::decide::schema::check(&json_schema.schema) {
                return Err(ApiError::validation(msg).field("response_format"));
            }
            let strict = json_schema.strict.unwrap_or(false);
            if strict && !crate::decide::provider_schema::strict_eligible(&json_schema.schema) {
                return Err(ApiError::validation(
                    "Strict json_schema requires additionalProperties: false and every declared property in required on all objects, and items on all arrays.",
                )
                .field("response_format"));
            }
            let chars = json_schema.name.chars().count()
                + json_schema.description.as_ref().map_or(0, |d| d.chars().count())
                + json_schema.schema.to_string().chars().count();
            Ok((
                Some(ResponseFormat::JsonSchema(ResponseSchema {
                    name: json_schema.name,
                    description: json_schema.description,
                    schema: json_schema.schema,
                    strict,
                })),
                chars,
            ))
        }
    }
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
    #[serde(default)]
    content: Option<OpenAiContent>,
    #[serde(default)]
    tool_calls: Vec<OpenAiToolCall>,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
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

pub(super) struct ParsedChat {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub response_format: Option<ResponseFormat>,
    pub max_tokens: u32,
    pub stream: bool,
    pub include_usage: bool,
}

impl ParsedChat {
    pub(super) fn uses_tools(&self) -> bool {
        !self.tools.is_empty() || self.has_tool_history() || self.parallel_tool_calls.is_some()
    }

    pub(super) fn has_tool_history(&self) -> bool {
        self.messages
            .iter()
            .any(|m| m.role == Role::Tool || !m.tool_calls.is_empty())
    }

    pub(super) fn estimated_input_tokens(&self) -> i64 {
        chat_input_tokens(
            self.system.as_deref(),
            &self.messages,
            &self.tools,
            self.tool_choice.as_ref(),
            self.response_format.as_ref(),
        )
    }

    pub(super) fn total_chars(&self, max_chars: usize) -> ApiResult<usize> {
        let tool_chars =
            crate::model::tools::validate_tools(&self.tools, self.tool_choice.as_ref(), max_chars)?;
        let format_chars = match &self.response_format {
            Some(ResponseFormat::JsonSchema(rs)) => {
                rs.name.chars().count()
                    + rs.description.as_ref().map_or(0, |d| d.chars().count())
                    + rs.schema.to_string().chars().count()
            }
            _ => 0,
        };
        Ok(messages_total_chars(&self.messages, self.system.as_deref()) + tool_chars + format_chars)
    }
}

fn messages_total_chars(messages: &[Message], system: Option<&str>) -> usize {
    messages
        .iter()
        .map(|m| {
            m.content.chars().count()
                + m.tool_call_id.as_ref().map_or(0, |s| s.chars().count())
                + m.tool_name.as_ref().map_or(0, |s| s.chars().count())
                + m.tool_calls
                    .iter()
                    .map(|tc| {
                        tc.id.chars().count()
                            + tc.name.chars().count()
                            + tc.arguments.chars().count()
                            + tc.thought_signature.as_ref().map_or(0, |s| s.chars().count())
                    })
                    .sum::<usize>()
        })
        .sum::<usize>()
        + system.as_ref().map_or(0, |s| s.chars().count())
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

pub(super) async fn parse_and_prepare(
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

    let (tools, tool_choice, tool_chars) =
        parse_tools_and_choice(raw.tools, raw.tool_choice, limits.model_max_input_chars)?;
    let (response_format, format_chars) = parse_response_format(raw.response_format)?;
    if raw.parallel_tool_calls.is_some() && tools.is_empty() {
        return Err(
            ApiError::validation("parallel_tool_calls requires at least one tool.")
                .field("parallel_tool_calls"),
        );
    }

    let mut sys_parts: Vec<String> = prompt_sys.into_iter().collect();
    let mut messages: Vec<Message> = prompt_usr
        .map(|content| Message::text(Role::User, content))
        .into_iter()
        .collect();
    let mut pairing = ToolPairingValidator::default();
    for m in raw.messages {
        let text = match m.content {
            Some(c) => extract_text(c)?,
            None => String::new(),
        };
        match m.role.as_str() {
            "system" | "developer" => {
                if !m.tool_calls.is_empty() || m.tool_call_id.is_some() {
                    return Err(ApiError::validation(
                        "system/developer messages cannot carry tool_calls or tool_call_id.",
                    )
                    .field("messages"));
                }
                pairing.on_non_tool_turn()?;
                sys_parts.push(text);
            }
            "user" => {
                if !m.tool_calls.is_empty() || m.tool_call_id.is_some() {
                    return Err(ApiError::validation(
                        "user messages cannot carry tool_calls or tool_call_id.",
                    )
                    .field("messages"));
                }
                pairing.on_non_tool_turn()?;
                messages.push(Message::text(Role::User, text));
            }
            "assistant" => {
                if m.tool_call_id.is_some() {
                    return Err(
                        ApiError::validation("assistant messages cannot carry tool_call_id.")
                            .field("messages"),
                    );
                }
                let tool_calls = parse_assistant_tool_calls(m.tool_calls)?;
                pairing.on_assistant(&tool_calls)?;
                messages.push(Message {
                    role: Role::Assistant,
                    content: text,
                    tool_calls,
                    tool_call_id: None,
                    tool_name: None,
                });
            }
            "tool" => {
                if !m.tool_calls.is_empty() {
                    return Err(
                        ApiError::validation("tool messages cannot carry tool_calls.").field("messages")
                    );
                }
                let call_id = m.tool_call_id.ok_or_else(|| {
                    ApiError::validation("tool messages require tool_call_id.").field("messages")
                })?;
                if let Some(ref name) = m.name
                    && !crate::model::tools::is_valid_tool_name(name)
                {
                    return Err(ApiError::validation("Invalid tool message name.").field("messages"));
                }
                let canonical_name = pairing.on_tool(&call_id, m.name.as_deref())?;
                messages.push(Message {
                    role: Role::Tool,
                    content: text,
                    tool_calls: Vec::new(),
                    tool_call_id: Some(call_id),
                    tool_name: Some(canonical_name),
                });
            }
            _ => {
                return Err(ApiError::validation(
                    "Unsupported message role; use system, developer, user, assistant, or tool.",
                )
                .field("messages"));
            }
        }
    }
    pairing.finish()?;
    if messages.is_empty() || messages.len() > kernel::config::MODEL_MAX_ITEMS {
        return Err(ApiError::validation(format!(
            "Send 1 to {} non-system messages.",
            kernel::config::MODEL_MAX_ITEMS
        ))
        .field("messages"));
    }
    let system = (!sys_parts.is_empty()).then(|| sys_parts.join("\n\n"));
    let msg_chars = messages_total_chars(&messages, system.as_deref()) + tool_chars + format_chars;
    if msg_chars > limits.model_max_input_chars {
        return Err(ApiError::validation(format!(
            "Keep message and schema text within {} characters total.",
            limits.model_max_input_chars
        ))
        .field("messages"));
    }
    Ok(ParsedChat {
        model,
        system,
        messages,
        tools,
        tool_choice,
        parallel_tool_calls: raw.parallel_tool_calls,
        response_format,
        max_tokens,
        stream: raw.stream,
        include_usage: raw.stream_options.is_some_and(|o| o.include_usage),
    })
}
