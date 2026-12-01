use kernel::{ApiError, ApiResult};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::bad;
use crate::{
    model::{
        ToolCall,
        tools::{has_reserved_serde_json_key, is_valid_tool_call_id, is_valid_tool_name},
    },
    openai_gateway::tools::{OpenAiExtraContent, attach_thought_signature, extract_thought_signature},
};

#[derive(Debug, Clone)]
pub(crate) enum NormalizedItem {
    Message { role: String, text: String },
    FunctionCall(ToolCall),
    FunctionCallOutput { call_id: String, output: String },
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
            let extra = obj
                .get("extra_content")
                .map(Option::<OpenAiExtraContent>::deserialize)
                .transpose()
                .map_err(|_| bad("Invalid function_call extra_content.", field))?
                .flatten();
            Ok(NormalizedItem::FunctionCall(ToolCall {
                id,
                name,
                arguments,
                thought_signature: extract_thought_signature(extra, field)?,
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

pub(super) fn parse_input(raw: Option<Value>, max_items: usize) -> ApiResult<Vec<NormalizedItem>> {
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
        NormalizedItem::FunctionCall(tc) => {
            let mut obj = json!({
                "type": "function_call",
                "call_id": tc.id,
                "name": tc.name,
                "arguments": tc.arguments,
            });
            attach_thought_signature(&mut obj, tc.thought_signature.as_deref());
            obj
        }
        NormalizedItem::FunctionCallOutput { call_id, output } => json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": output,
        }),
    }
}
