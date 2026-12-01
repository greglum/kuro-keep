//! OpenAI `/v1/chat/completions` tool definition, `tool_choice`, and tool-message parsers and
//! validators.

use std::collections::{HashMap, HashSet};

use kernel::{ApiError, ApiResult};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::model::{
    ToolCall, ToolChoice, ToolDefinition,
    tools::{is_valid_thought_signature, is_valid_tool_call_id, is_valid_tool_name, validate_tools},
};

#[derive(Deserialize)]
pub(super) struct OpenAiTool {
    #[serde(rename = "type")]
    kind: String,
    function: OpenAiToolFunction,
}

#[derive(Deserialize)]
struct OpenAiToolFunction {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<Value>,
    #[serde(default)]
    strict: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct OpenAiToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: OpenAiToolCallFunction,
    #[serde(default)]
    extra_content: Option<OpenAiExtraContent>,
}

#[derive(Deserialize)]
pub(crate) struct OpenAiExtraContent {
    #[serde(default)]
    google: Option<GoogleExtraContent>,
}

#[derive(Deserialize)]
struct GoogleExtraContent {
    #[serde(default)]
    thought_signature: Option<String>,
}

#[derive(Deserialize)]
struct OpenAiToolCallFunction {
    name: String,
    arguments: String,
}

/// Read and validate `extra_content.google.thought_signature` from a client or stored tool call.
pub(crate) fn extract_thought_signature(
    extra: Option<OpenAiExtraContent>,
    field: &'static str,
) -> ApiResult<Option<String>> {
    let sig = extra.and_then(|e| e.google).and_then(|g| g.thought_signature);
    if sig.as_deref().is_some_and(|s| !is_valid_thought_signature(s)) {
        return Err(ApiError::validation("Invalid tool_call thought_signature.").field(field));
    }
    Ok(sig)
}

/// Add `extra_content.google.thought_signature` to a tool-call object; no signature adds nothing.
pub(crate) fn attach_thought_signature(obj: &mut Value, sig: Option<&str>) {
    if let Some(sig) = sig {
        obj["extra_content"] = json!({ "google": { "thought_signature": sig } });
    }
}

/// Parse and validate OpenAI `tools[]` and `tool_choice`, returning normalized definitions,
/// normalized choice, and total serialized schema characters for input caps & token accounting.
pub(super) fn parse_tools_and_choice(
    raw_tools: Option<Vec<OpenAiTool>>,
    raw_choice: Option<Value>,
    max_chars: usize,
) -> ApiResult<(Vec<ToolDefinition>, Option<ToolChoice>, usize)> {
    let mut tools = Vec::new();
    if let Some(list) = raw_tools {
        for t in list {
            if t.kind != "function" {
                return Err(
                    ApiError::validation("Only tools with type 'function' are supported.").field("tools"),
                );
            }
            tools.push(ToolDefinition {
                name: t.function.name,
                description: t.function.description,
                parameters: t
                    .function
                    .parameters
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                strict: t.function.strict,
            });
        }
    }
    let choice = match raw_choice {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(match s.as_str() {
            "auto" => ToolChoice::Auto,
            "none" => ToolChoice::None,
            "required" => ToolChoice::Required,
            _ => {
                return Err(ApiError::validation(
                    "tool_choice must be 'auto', 'none', 'required', or a named function object.",
                )
                .field("tool_choice"));
            }
        }),
        Some(Value::Object(obj)) => {
            let kind = obj.get("type").and_then(Value::as_str);
            let name = obj
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str);
            match (kind, name) {
                (Some("function"), Some(n)) if !n.is_empty() => {
                    Some(ToolChoice::Named { name: n.to_owned() })
                }
                _ => {
                    return Err(ApiError::validation(
                        "Object tool_choice must be {\"type\":\"function\",\"function\":{\"name\":\"...\"}}.",
                    )
                    .field("tool_choice"));
                }
            }
        }
        Some(_) => {
            return Err(ApiError::validation("Invalid tool_choice value.").field("tool_choice"));
        }
    };
    let chars = validate_tools(&tools, choice.as_ref(), max_chars)?;
    Ok((tools, choice, chars))
}

/// Parse an assistant message's `tool_calls[]` array and validate IDs, function names, and JSON syntax.
pub(super) fn parse_assistant_tool_calls(raw: Vec<OpenAiToolCall>) -> ApiResult<Vec<ToolCall>> {
    if raw.len() > crate::model::tools::MAX_TOOLS {
        return Err(ApiError::validation("Too many tool_calls on one assistant message.").field("messages"));
    }
    let mut out = Vec::with_capacity(raw.len());
    for tc in raw {
        if tc.kind != "function" {
            return Err(
                ApiError::validation("Only tool_calls with type 'function' are supported.").field("messages"),
            );
        }
        if !is_valid_tool_call_id(&tc.id) {
            return Err(ApiError::validation("Invalid tool_call id.").field("messages"));
        }
        if !is_valid_tool_name(&tc.function.name) {
            return Err(ApiError::validation("Invalid tool_call function name.").field("messages"));
        }
        if !tc.function.arguments.trim().is_empty()
            && (crate::model::tools::has_reserved_serde_json_key(&tc.function.arguments)
                || serde_json::from_str::<Value>(&tc.function.arguments).is_err())
        {
            return Err(ApiError::validation(
                "Assistant tool_call arguments must be valid JSON within nesting limits.",
            )
            .field("messages"));
        }
        let thought_signature = extract_thought_signature(tc.extra_content, "messages")?;
        out.push(ToolCall {
            id: tc.id,
            name: tc.function.name,
            arguments: tc.function.arguments,
            thought_signature,
        });
    }
    Ok(out)
}

/// Incremental turn-adjacent 1-to-1 tool pairing validator run against the ORIGINAL message
/// sequence before system/developer instructions are extracted:
/// - No duplicate assistant `tool_call_id` across the conversation.
/// - Every assistant message carrying `tool_calls` must be immediately followed by exact
///   1-to-1 `role: "tool"` messages for every emitted `tool_call_id` (no missing, duplicate,
///   or out-of-turn results, and no intervening `system`, `developer`, `user`, or `assistant` turn).
/// - Each tool result's optional `name` must match the original call if supplied, and is
///   normalized to the original call's function name for downstream adapters and accounting.
#[derive(Default)]
pub(crate) struct ToolPairingValidator {
    seen_ids: HashSet<String>,
    pending: HashMap<String, String>,
}

impl ToolPairingValidator {
    pub(crate) fn on_non_tool_turn(&self) -> ApiResult<()> {
        if !self.pending.is_empty() {
            return Err(ApiError::validation(
                "Assistant tool_calls must be immediately followed by matching tool results before another message.",
            )
            .field("messages"));
        }
        Ok(())
    }

    pub(crate) fn on_assistant(&mut self, tool_calls: &[ToolCall]) -> ApiResult<()> {
        self.on_non_tool_turn()?;
        for tc in tool_calls {
            if !self.seen_ids.insert(tc.id.clone()) {
                return Err(
                    ApiError::validation("Duplicate assistant tool_call id in messages.").field("messages"),
                );
            }
            self.pending.insert(tc.id.clone(), tc.name.clone());
        }
        Ok(())
    }

    pub(crate) fn on_tool(&mut self, call_id: &str, supplied_name: Option<&str>) -> ApiResult<String> {
        if !is_valid_tool_call_id(call_id) {
            return Err(ApiError::validation("Invalid tool_call_id on tool message.").field("messages"));
        }
        let Some(expected_name) = self.pending.remove(call_id) else {
            return Err(ApiError::validation(
                "Each tool message must match an unanswered tool_call_id from the immediately preceding assistant message.",
            )
            .field("messages"));
        };
        if let Some(supplied) = supplied_name
            && supplied != expected_name
        {
            return Err(ApiError::validation(
                "Tool message name does not match the referenced assistant tool_call function name.",
            )
            .field("messages"));
        }
        Ok(expected_name)
    }

    pub(crate) fn finish(self) -> ApiResult<()> {
        if !self.pending.is_empty() {
            return Err(
                ApiError::validation("Missing tool result for one or more assistant tool_calls.")
                    .field("messages"),
            );
        }
        Ok(())
    }
}

/// Format completed `ToolCall`s into OpenAI's `choices[0].message.tool_calls` array.
pub(super) fn openai_tool_calls_json(calls: &[ToolCall]) -> Vec<Value> {
    calls
        .iter()
        .map(|tc| {
            let mut obj = json!({
                "id": tc.id,
                "type": "function",
                "function": {
                    "name": tc.name,
                    "arguments": tc.arguments,
                }
            });
            attach_thought_signature(&mut obj, tc.thought_signature.as_deref());
            obj
        })
        .collect()
}
