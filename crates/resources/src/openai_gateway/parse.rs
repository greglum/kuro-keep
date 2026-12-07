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
    temperature: Option<Value>,
    #[serde(default)]
    top_p: Option<Value>,
    #[serde(default)]
    stop: Option<Value>,
    #[serde(default)]
    kurokeep: Option<KurokeepExt>,
    #[serde(
        default,
        rename = "kurogate",
        deserialize_with = "crate::openai_gateway::parse::retired_prompt_field"
    )]
    retired_prompt: bool,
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

/// Parse and validate a `json_schema` structured-output specification across gateway surfaces.
pub(crate) fn parse_json_schema_format(
    name: &str,
    description: Option<String>,
    schema: Value,
    strict: Option<bool>,
    err_field: &'static str,
) -> ApiResult<(ResponseFormat, usize)> {
    if !crate::model::tools::is_valid_tool_name(name) {
        return Err(ApiError::validation(
            "response_format.json_schema.name must be 1 to 64 ASCII letters, digits, '_' or '-'.",
        )
        .field(err_field));
    }
    if let Some(desc) = &description
        && (desc.chars().count() > MAX_RESPONSE_SCHEMA_DESC_CHARS || desc.chars().any(char::is_control))
    {
        return Err(ApiError::validation(format!(
            "response_format.json_schema.description must be at most {MAX_RESPONSE_SCHEMA_DESC_CHARS} non-control characters."
        ))
        .field(err_field));
    }
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err(ApiError::validation(
            "response_format.json_schema.schema must declare a top-level object type.",
        )
        .field(err_field));
    }
    if let Err(msg) = crate::decide::schema::check(&schema) {
        return Err(ApiError::validation(msg).field(err_field));
    }
    let strict = strict.unwrap_or(false);
    if strict && !crate::decide::provider_schema::strict_eligible(&schema) {
        return Err(ApiError::validation(
            "Strict json_schema requires additionalProperties: false and every declared property in required on all objects, and items on all arrays.",
        )
        .field(err_field));
    }
    let chars = name.chars().count()
        + description.as_ref().map_or(0, |d| d.chars().count())
        + schema.to_string().chars().count();
    Ok((
        ResponseFormat::JsonSchema(ResponseSchema {
            name: name.to_owned(),
            description,
            schema,
            strict,
        }),
        chars,
    ))
}

fn parse_response_format(raw: Option<OpenAiResponseFormat>) -> ApiResult<(Option<ResponseFormat>, usize)> {
    let Some(raw) = raw else {
        return Ok((None, 0));
    };
    match raw {
        OpenAiResponseFormat::Text {} => Ok((None, 0)),
        OpenAiResponseFormat::JsonObject {} => Ok((Some(ResponseFormat::JsonObject), 0)),
        OpenAiResponseFormat::JsonSchema { json_schema } => {
            let (rf, chars) = parse_json_schema_format(
                &json_schema.name,
                json_schema.description,
                json_schema.schema,
                json_schema.strict,
                "response_format",
            )?;
            Ok((Some(rf), chars))
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct KurokeepExt {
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
    pub sampling: crate::model::sampling::SamplingParams,
}

impl ParsedChat {
    pub(super) fn uses_tools(&self) -> bool {
        !self.tools.is_empty() || self.has_tool_history() || self.parallel_tool_calls.is_some()
    }

    pub(super) fn has_tool_history(&self) -> bool {
        Message::has_tool_history(&self.messages)
    }
}

pub(crate) fn retired_prompt_field<'de, D: serde::Deserializer<'de>>(de: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(de).map(|_| true)
}

fn parse_prompt_binding(
    headers: &HeaderMap,
    ext: Option<KurokeepExt>,
    retired_prompt: bool,
) -> ApiResult<Option<KurokeepExt>> {
    if retired_prompt {
        return Err(ApiError::validation("kurogate has been removed; use kurokeep.").field("kurogate"));
    }
    if headers.contains_key("x-kurogate-prompt") {
        return Err(
            ApiError::validation("x-kurogate-prompt has been removed; use x-kurokeep-prompt.")
                .field("x-kurogate-prompt"),
        );
    }
    if ext.is_some() {
        return Ok(ext);
    }
    let Some(raw) = headers.get("x-kurokeep-prompt") else {
        return Ok(None);
    };
    let s = raw
        .to_str()
        .map_err(|_| ApiError::validation("x-kurokeep-prompt must be ASCII.").field("x-kurokeep-prompt"))?
        .trim();
    if s.is_empty() {
        return Ok(None);
    }
    let (id, version) = if let Some((id, ver)) = s.split_once('@') {
        let parsed_ver = ver.parse().map_err(|_| {
            ApiError::validation("Invalid version in x-kurokeep-prompt.").field("x-kurokeep-prompt")
        })?;
        (id, Some(parsed_ver))
    } else {
        (s, None)
    };
    Ok(Some(KurokeepExt {
        prompt_id: id.to_owned(),
        prompt_version: version,
        variables: Map::new(),
    }))
}

pub(crate) async fn resolve_prompt(
    state: &State,
    app_id: &str,
    headers: &HeaderMap,
    ext: Option<KurokeepExt>,
    retired_prompt: bool,
) -> ApiResult<Option<RenderedPrompt>> {
    let Some(target) = parse_prompt_binding(headers, ext, retired_prompt)? else {
        return Ok(None);
    };
    let max_chars = state.kernel.config.limits.model_max_input_chars;
    Ok(Some(
        load_and_render(
            &state.kernel.db,
            Some(app_id),
            &target.prompt_id,
            target.prompt_version,
            &target.variables,
            max_chars,
        )
        .await?,
    ))
}

pub(crate) fn resolve_model(requested: Option<String>, default: Option<String>) -> ApiResult<String> {
    let model = requested
        .filter(|model| !model.trim().is_empty())
        .or(default)
        .ok_or_else(|| ApiError::validation("model is required.").field("model"))?;
    if !is_valid_id(&model) {
        return Err(ApiError::validation("Invalid model resource id.").field("model"));
    }
    Ok(model)
}

pub(super) async fn parse_and_prepare(
    state: &State,
    app_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<ParsedChat> {
    let raw_str = crate::model::tools::check_raw_json_body(body, crate::model::tools::MAX_RAW_JSON_DEPTH)?;
    let raw: ChatCompletionBody = serde_json::from_str(raw_str)
        .map_err(|_| ApiError::validation("Invalid JSON body for chat completions."))?;
    if raw.n.is_some_and(|n| n != 1) {
        return Err(ApiError::validation("Only n=1 is supported.").field("n"));
    }
    let rendered = resolve_prompt(state, app_id, headers, raw.kurokeep, raw.retired_prompt).await?;
    let (prompt_sys, prompt_usr, default_model, default_max) = match rendered {
        Some(p) => (p.system, p.user, p.default_model, p.default_max_tokens),
        None => (None, None, None, None),
    };

    let model = resolve_model(raw.model, default_model)?;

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
    let sampling = crate::model::sampling::SamplingParams {
        temperature: crate::model::sampling::parse_temperature(raw.temperature)?,
        top_p: crate::model::sampling::parse_top_p(raw.top_p)?,
        stop: crate::model::sampling::parse_stop(raw.stop, "stop")?,
    };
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
    if messages.is_empty() || messages.len() > limits.model_max_items {
        return Err(ApiError::validation(format!(
            "Send 1 to {} non-system messages.",
            limits.model_max_items
        ))
        .field("messages"));
    }
    let system = (!sys_parts.is_empty()).then(|| sys_parts.join("\n\n"));
    let msg_chars: usize = messages.iter().map(Message::char_count).sum::<usize>()
        + system.as_ref().map_or(0, |s| s.chars().count())
        + tool_chars
        + format_chars;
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
        sampling,
    })
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn parse_prompt_header_rejects_retired_kurogate_header() {
        let mut headers = HeaderMap::new();
        headers.insert("x-kurogate-prompt", HeaderValue::from_static("triage@1"));
        let ext = KurokeepExt {
            prompt_id: "current".to_owned(),
            prompt_version: None,
            variables: Map::new(),
        };
        let err = parse_prompt_binding(&headers, Some(ext), false)
            .err()
            .expect("retired header should fail closed even with a supported body field");
        assert_eq!(
            err.message.as_deref(),
            Some("x-kurogate-prompt has been removed; use x-kurokeep-prompt.")
        );
        assert_eq!(err.field.as_deref(), Some("x-kurogate-prompt"));
    }
}
