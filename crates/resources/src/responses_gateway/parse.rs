//! Request parsing, item normalization, and tool/schema/metadata validation for `/v1/responses`.

use axum::http::HeaderMap;
use kernel::{ApiError, ApiResult, id::is_valid_id};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    capabilities::{
        ProviderOptions,
        provider_options::{OpenAiOptions, ReasoningEffort},
    },
    model::{
        ResponseFormat, ToolCall, ToolChoice, ToolDefinition,
        tools::{
            MAX_RAW_JSON_DEPTH, check_raw_json_body, has_reserved_serde_json_key, is_valid_tool_call_id,
            is_valid_tool_name, validate_tools,
        },
    },
    openai_gateway::parse::{KurokeepExt, parse_json_schema_format, resolve_prompt},
    state::State,
};

#[derive(Deserialize)]
struct ResponsesBody {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    previous_response_id: Option<String>,
    #[serde(default)]
    store: Option<bool>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    tools: Option<Vec<Value>>,
    #[serde(default)]
    tool_choice: Option<Value>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    text: Option<Value>,
    #[serde(default)]
    reasoning: Option<Value>,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default, alias = "kurogate")]
    kurokeep: Option<KurokeepExt>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResponsesText {
    #[serde(default)]
    format: Option<ResponsesTextFormat>,
    #[serde(default)]
    verbosity: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ResponsesTextFormat {
    Text {},
    JsonObject {},
    JsonSchema {
        name: String,
        #[serde(default)]
        description: Option<String>,
        schema: Value,
        #[serde(default)]
        strict: Option<bool>,
    },
}

#[derive(Deserialize)]
struct RawToolFn {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<Value>,
    #[serde(default)]
    strict: Option<bool>,
}

#[derive(Deserialize)]
struct RawTool {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<Value>,
    #[serde(default)]
    strict: Option<bool>,
    #[serde(default)]
    function: Option<RawToolFn>,
}

#[derive(Debug, Clone)]
pub(crate) enum NormalizedItem {
    Message { role: String, text: String },
    FunctionCall(ToolCall),
    FunctionCallOutput { call_id: String, output: String },
}

pub(crate) struct ParsedRequest {
    pub model: String,
    pub instructions: Option<String>,
    pub prompt_sys: Option<String>,
    pub prompt_usr: Option<String>,
    pub input_items: Vec<NormalizedItem>,
    pub previous_response_id: Option<Uuid>,
    pub store: Option<bool>,
    pub stream: bool,
    pub max_output_tokens: u32,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub response_format: Option<ResponseFormat>,
    pub provider_options: Option<ProviderOptions>,
    pub reasoning: Option<Value>,
    pub metadata: Map<String, Value>,
    pub tool_chars: usize,
    pub format_chars: usize,
}

pub(crate) fn bad(msg: impl Into<String>, field: &'static str) -> ApiError {
    ApiError::validation(msg).field(field)
}

pub(crate) fn parse_response_id(raw: &str) -> Option<Uuid> {
    if let Some(hex) = raw.strip_prefix("resp_") {
        return (hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| Uuid::parse_str(hex).ok())
            .flatten();
    }
    ((raw.len() == 32 || raw.len() == 36) && raw.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .then(|| Uuid::parse_str(raw).ok())
        .flatten()
}

pub(crate) fn format_response_id(id: Uuid) -> String {
    format!("resp_{}", id.simple())
}

fn extract_text(content: Option<&Value>, field: &'static str) -> ApiResult<String> {
    match content {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Array(parts)) => {
            let mut out = String::new();
            for p in parts {
                let obj = p
                    .as_object()
                    .ok_or_else(|| bad("Content parts must be JSON objects.", field))?;
                let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
                if !matches!(kind, "input_text" | "output_text" | "text") {
                    return Err(bad(
                        "Only input_text, output_text, and text blocks are supported.",
                        field,
                    ));
                }
                let text = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| bad("Text blocks require a string 'text' field.", field))?;
                if !out.is_empty() && !text.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
            Ok(out)
        }
        Some(_) => Err(bad("Message content must be a string or block array.", field)),
    }
}

fn parse_item_object(obj: &Map<String, Value>, field: &'static str) -> ApiResult<NormalizedItem> {
    let kind = match obj.get("type").and_then(Value::as_str) {
        Some(k) => k,
        None if obj.get("role").is_some() => "message",
        None => return Err(bad("Each input item must declare a 'type'.", field)),
    };
    let str_field = |k: &str, msg: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| bad(msg, field))
    };
    match kind {
        "message" => {
            let role = str_field("role", "Message items require a string 'role'.")?;
            if !matches!(role.as_str(), "system" | "developer" | "user" | "assistant") {
                return Err(bad("Use role system, developer, user, or assistant.", field));
            }
            Ok(NormalizedItem::Message {
                role,
                text: extract_text(obj.get("content"), field)?,
            })
        }
        "function_call" => {
            let id = str_field("call_id", "Invalid function_call call_id.")?;
            let name = str_field("name", "Invalid function_call name.")?;
            let arguments = str_field("arguments", "function_call requires string arguments.")?;
            if !is_valid_tool_call_id(&id) {
                return Err(bad("Invalid function_call call_id.", field));
            }
            if !is_valid_tool_name(&name) {
                return Err(bad("Invalid function_call name.", field));
            }
            if !arguments.trim().is_empty()
                && (has_reserved_serde_json_key(&arguments)
                    || serde_json::from_str::<Value>(&arguments).is_err())
            {
                return Err(bad("function_call arguments must be valid JSON.", field));
            }
            Ok(NormalizedItem::FunctionCall(ToolCall {
                id,
                name,
                arguments,
                thought_signature: None,
            }))
        }
        "function_call_output" => {
            let call_id = str_field("call_id", "Invalid function_call_output call_id.")?;
            if !is_valid_tool_call_id(&call_id) {
                return Err(bad("Invalid function_call_output call_id.", field));
            }
            let output = str_field("output", "function_call_output requires string output.")?;
            Ok(NormalizedItem::FunctionCallOutput { call_id, output })
        }
        _ => Err(bad("Unsupported input item type.", field)),
    }
}

fn parse_input(raw: Option<Value>, max_items: usize) -> ApiResult<Vec<NormalizedItem>> {
    match raw {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(vec![NormalizedItem::Message {
            role: "user".to_owned(),
            text: s,
        }]),
        Some(Value::Array(items)) => {
            if items.len() > max_items.saturating_mul(2) {
                return Err(bad("Too many input items.", "input"));
            }
            items
                .iter()
                .map(|v| {
                    let obj = v
                        .as_object()
                        .ok_or_else(|| bad("Each input item must be an object.", "input"))?;
                    parse_item_object(obj, "input")
                })
                .collect()
        }
        Some(_) => Err(bad("input must be a string or an array of items.", "input")),
    }
}

pub(crate) fn parse_stored_items(val: &Value) -> ApiResult<Vec<NormalizedItem>> {
    let arr = val
        .as_array()
        .ok_or_else(|| ApiError::internal("stored response items were not an array"))?;
    arr.iter()
        .map(|v| {
            let obj = v
                .as_object()
                .ok_or_else(|| ApiError::internal("stored item was not an object"))?;
            parse_item_object(obj, "input")
                .map_err(|_| ApiError::internal("stored response item had invalid structure"))
        })
        .collect()
}

pub(crate) fn item_to_json(item: &NormalizedItem) -> Value {
    match item {
        NormalizedItem::Message { role, text } => json!({
            "type": "message",
            "role": role,
            "content": [{ "type": if role == "assistant" { "output_text" } else { "input_text" }, "text": text }],
        }),
        NormalizedItem::FunctionCall(tc) => json!({
            "type": "function_call",
            "call_id": tc.id,
            "name": tc.name,
            "arguments": tc.arguments,
        }),
        NormalizedItem::FunctionCallOutput { call_id, output } => json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": output,
        }),
    }
}

fn parse_tools_and_choice(
    raw_tools: Option<Vec<Value>>,
    raw_choice: Option<Value>,
    max_chars: usize,
) -> ApiResult<(Vec<ToolDefinition>, Option<ToolChoice>, usize)> {
    let mut tools = Vec::new();
    for v in raw_tools.unwrap_or_default() {
        let rt: RawTool = serde_json::from_value(v).map_err(|_| bad("Invalid tool definition.", "tools"))?;
        if rt.kind != "function" {
            return Err(bad("Only tools with type 'function' are supported.", "tools"));
        }
        let (name, description, parameters, strict) = match (rt.name, rt.function) {
            (Some(name), _) => (name, rt.description, rt.parameters, rt.strict),
            (None, Some(f)) => (f.name, f.description, f.parameters, f.strict),
            (None, None) => return Err(bad("Function tool requires a name.", "tools")),
        };
        let parameters = parameters.unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        if has_reserved_serde_json_key(&parameters.to_string()) {
            return Err(bad("Tool parameters contain a reserved JSON key.", "tools"));
        }
        tools.push(ToolDefinition {
            name,
            description,
            parameters,
            strict,
        });
    }
    let choice = match raw_choice {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(match s.as_str() {
            "auto" => ToolChoice::Auto,
            "none" => ToolChoice::None,
            "required" => ToolChoice::Required,
            _ => return Err(bad("Invalid tool_choice string.", "tool_choice")),
        }),
        Some(Value::Object(obj)) => {
            let kind = obj.get("type").and_then(Value::as_str);
            let name = obj
                .get("name")
                .or_else(|| obj.get("function").and_then(|f| f.get("name")))
                .and_then(Value::as_str);
            match (kind, name) {
                (Some("function"), Some(n)) if !n.is_empty() => {
                    Some(ToolChoice::Named { name: n.to_owned() })
                }
                _ => return Err(bad("Invalid object tool_choice.", "tool_choice")),
            }
        }
        Some(_) => return Err(bad("Invalid tool_choice value.", "tool_choice")),
    };
    let chars = validate_tools(&tools, choice.as_ref(), max_chars)?;
    Ok((tools, choice, chars))
}

fn parse_text_format(raw: Option<Value>) -> ApiResult<(Option<ResponseFormat>, usize)> {
    let Some(val) = raw.filter(|v| !v.is_null()) else {
        return Ok((None, 0));
    };
    let parsed: ResponsesText =
        serde_json::from_value(val).map_err(|_| bad("Invalid text specification.", "text"))?;
    if let Some(v) = &parsed.verbosity
        && !matches!(v.as_str(), "low" | "medium" | "high")
    {
        return Err(bad(
            "text.verbosity must be 'low', 'medium', or 'high'.",
            "text.verbosity",
        ));
    }
    match parsed.format {
        None | Some(ResponsesTextFormat::Text {}) => Ok((None, 0)),
        Some(ResponsesTextFormat::JsonObject {}) => Ok((Some(ResponseFormat::JsonObject), 0)),
        Some(ResponsesTextFormat::JsonSchema {
            name,
            description,
            schema,
            strict,
        }) => {
            if has_reserved_serde_json_key(&schema.to_string()) {
                return Err(bad(
                    "text.format.schema contains a reserved JSON key.",
                    "text.format",
                ));
            }
            let (rf, chars) = parse_json_schema_format(&name, description, schema, strict, "text.format")?;
            Ok((Some(rf), chars))
        }
    }
}

fn parse_reasoning(raw: Option<Value>) -> ApiResult<(Option<Value>, Option<ProviderOptions>)> {
    let Some(val) = raw.filter(|v| !v.is_null()) else {
        return Ok((None, None));
    };
    let map = val
        .as_object()
        .ok_or_else(|| bad("reasoning must be a JSON object.", "reasoning"))?;
    let serialized = val.to_string();
    if map.len() > 8 || serialized.chars().count() > 1024 || has_reserved_serde_json_key(&serialized) {
        return Err(bad("reasoning object exceeds size or key limits.", "reasoning"));
    }
    if map.get("summary").is_some_and(|v| !v.is_null()) {
        return Err(ApiError::with_message(
            kernel::Code::UnsupportedOption,
            "reasoning.summary streaming items are not supported yet.",
        )
        .field("reasoning.summary"));
    }
    let effort = match map.get("effort").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(match v.as_str() {
            Some("none") => ReasoningEffort::None,
            Some("minimal") => ReasoningEffort::Minimal,
            Some("low") => ReasoningEffort::Low,
            Some("medium") => ReasoningEffort::Medium,
            Some("high") => ReasoningEffort::High,
            Some("xhigh") => ReasoningEffort::Xhigh,
            _ => return Err(bad("Invalid reasoning.effort value.", "reasoning")),
        }),
    };
    let provider_options = effort.map(|e| ProviderOptions {
        openai_compatible: Some(OpenAiOptions {
            reasoning_effort: Some(e),
        }),
        ..Default::default()
    });
    Ok((Some(val), provider_options))
}

fn parse_metadata(raw: Option<Value>) -> ApiResult<Map<String, Value>> {
    let Some(val) = raw.filter(|v| !v.is_null()) else {
        return Ok(Map::new());
    };
    let map: Map<String, Value> =
        serde_json::from_value(val).map_err(|_| bad("metadata must be a JSON object.", "metadata"))?;
    if map.len() > 16 {
        return Err(bad("metadata supports at most 16 entries.", "metadata"));
    }
    for (k, v) in &map {
        if k.is_empty()
            || k.chars().count() > 64
            || k.chars().any(char::is_control)
            || k.starts_with("$serde_json::")
        {
            return Err(bad("Invalid metadata key.", "metadata"));
        }
        let s = v
            .as_str()
            .ok_or_else(|| bad("metadata values must be strings.", "metadata"))?;
        if s.chars().count() > 512 {
            return Err(bad("metadata value exceeds 512 characters.", "metadata"));
        }
    }
    Ok(map)
}

pub(super) async fn parse_request(
    state: &State,
    app_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<ParsedRequest> {
    let raw_str = check_raw_json_body(body, MAX_RAW_JSON_DEPTH)?;
    let raw: ResponsesBody = serde_json::from_str(raw_str)
        .map_err(|_| ApiError::validation("Invalid JSON body for responses."))?;
    let rendered = resolve_prompt(state, app_id, headers, raw.kurokeep).await?;
    let (prompt_sys, prompt_usr, default_model, default_max) = match rendered {
        Some(p) => (p.system, p.user, p.default_model, p.default_max_tokens),
        None => (None, None, None, None),
    };
    let model = raw
        .model
        .filter(|m| !m.trim().is_empty())
        .or(default_model)
        .ok_or_else(|| bad("model is required.", "model"))?;
    if !is_valid_id(&model) {
        return Err(bad("Invalid model resource id.", "model"));
    }
    let limits = &state.kernel.config.limits;
    let max_output_tokens = raw
        .max_output_tokens
        .or(default_max)
        .unwrap_or(limits.model_max_output_tokens);
    if max_output_tokens == 0
        || max_output_tokens > limits.model_max_output_tokens
        || i32::try_from(max_output_tokens).is_err()
    {
        return Err(bad(
            format!(
                "max_output_tokens must be between 1 and {}.",
                limits.model_max_output_tokens
            ),
            "max_output_tokens",
        ));
    }
    let previous_response_id = match raw.previous_response_id.as_deref() {
        None => None,
        Some(s) => Some(
            parse_response_id(s)
                .ok_or_else(|| bad("Invalid previous_response_id format.", "previous_response_id"))?,
        ),
    };
    let (tools, tool_choice, tool_chars) =
        parse_tools_and_choice(raw.tools, raw.tool_choice, limits.model_max_input_chars)?;
    let parallel_tool_calls = (!tools.is_empty()).then_some(raw.parallel_tool_calls).flatten();
    let (response_format, format_chars) = parse_text_format(raw.text)?;
    let (reasoning, provider_options) = parse_reasoning(raw.reasoning)?;

    Ok(ParsedRequest {
        model,
        instructions: raw.instructions.filter(|s| !s.trim().is_empty()),
        prompt_sys,
        prompt_usr,
        input_items: parse_input(raw.input, limits.model_max_items)?,
        previous_response_id,
        store: raw.store,
        stream: raw.stream,
        max_output_tokens,
        tools,
        tool_choice,
        parallel_tool_calls,
        response_format,
        provider_options,
        reasoning,
        metadata: parse_metadata(raw.metadata)?,
        tool_chars,
        format_chars,
    })
}
