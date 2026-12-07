//! Request parsing, item normalization, and tool/schema/metadata validation for `/v1/responses`.

use axum::http::HeaderMap;
use kernel::{ApiError, ApiResult};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    capabilities::{
        ProviderOptions,
        provider_options::{OpenAiOptions, ReasoningEffort},
    },
    model::{
        ResponseFormat, ToolChoice, ToolDefinition,
        tools::{MAX_RAW_JSON_DEPTH, check_raw_json_body, has_reserved_serde_json_key, validate_tools},
    },
    openai_gateway::parse::{KurokeepExt, parse_json_schema_format, resolve_model, resolve_prompt},
    state::State,
};
pub(crate) use items::*;

mod items;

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
    #[serde(default)]
    temperature: Option<Value>,
    #[serde(default)]
    top_p: Option<Value>,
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
    pub sampling: crate::model::sampling::SamplingParams,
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
    // Accept valid values for client compatibility. Providers do not receive this option.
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
    let rendered = resolve_prompt(state, app_id, headers, raw.kurokeep, raw.retired_prompt).await?;
    let (prompt_sys, prompt_usr, default_model, default_max) = match rendered {
        Some(p) => (p.system, p.user, p.default_model, p.default_max_tokens),
        None => (None, None, None, None),
    };
    let model = resolve_model(raw.model, default_model)?;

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
        sampling: crate::model::sampling::SamplingParams {
            temperature: crate::model::sampling::parse_temperature(raw.temperature)?,
            top_p: crate::model::sampling::parse_top_p(raw.top_p)?,
            stop: Vec::new(),
        },
    })
}
