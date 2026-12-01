//! OpenAI Responses wire-format builders (`ResponseMeta`, output items, usage, and tool JSON).

use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::parse::format_response_id;
use crate::{
    model::{
        ResponseFormat, TokenBreakdown, ToolCall, ToolChoice, ToolDefinition,
        tools::is_valid_thought_signature,
    },
    openai_gateway::tools::attach_thought_signature,
};

#[derive(Clone)]
pub(super) struct ResponseMeta {
    pub response_id: Uuid,
    pub created_at: OffsetDateTime,
    pub public_model: String,
    pub target_model: String,
    pub route_id: Option<String>,
    pub request_id: Uuid,
    pub app_id: String,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub previous_response_id: Option<Uuid>,
    pub chain_depth: i32,
    pub expected_generation: i64,
    pub should_store: bool,
    pub instructions: Option<String>,
    pub input_items: Value,
    pub tools: Value,
    pub tool_choice: Option<Value>,
    pub parallel_tool_calls: Option<bool>,
    pub max_output_tokens: i32,
    pub text_format: Option<Value>,
    pub reasoning: Option<Value>,
    pub metadata: Value,
}

impl ResponseMeta {
    pub(super) fn to_json(
        &self,
        status: &str,
        output: Value,
        usage: Option<Value>,
        incomplete_details: Option<Value>,
        error: Option<Value>,
    ) -> Value {
        json!({
            "id": format_response_id(self.response_id),
            "object": "response",
            "created_at": self.created_at.unix_timestamp(),
            "status": status,
            "model": self.public_model,
            "previous_response_id": self.previous_response_id.map(format_response_id),
            "instructions": self.instructions,
            "output": output,
            "parallel_tool_calls": self.parallel_tool_calls.unwrap_or(true),
            "tools": self.tools,
            "tool_choice": self.tool_choice.as_ref().cloned().unwrap_or_else(|| json!("auto")),
            "text": {
                "format": self.text_format.as_ref().cloned().unwrap_or_else(|| json!({ "type": "text" }))
            },
            "reasoning": self.reasoning,
            "max_output_tokens": i64::from(self.max_output_tokens),
            "metadata": self.metadata,
            "usage": usage,
            "incomplete_details": incomplete_details,
            "error": error,
        })
    }
}

pub(super) fn responses_usage_json(
    input_tokens: i64,
    output_tokens: i64,
    breakdown: TokenBreakdown,
) -> Value {
    let input = input_tokens.max(0);
    let output = output_tokens.max(0);
    let clamped = breakdown.clamp_to_totals(input, output);
    json!({
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": input.saturating_add(output),
        "input_tokens_details": {
            "cached_tokens": clamped.cache_read.unwrap_or(0),
        },
        "output_tokens_details": {
            "reasoning_tokens": clamped.reasoning.unwrap_or(0),
        },
    })
}

pub(super) fn completion_status(finish_reason: Option<&str>) -> (&'static str, Option<Value>) {
    match finish_reason {
        Some("length") => ("incomplete", Some(json!({ "reason": "max_output_tokens" }))),
        Some("content_filter") => ("incomplete", Some(json!({ "reason": "content_filter" }))),
        _ => ("completed", None),
    }
}

pub(super) fn build_message_item(id: &str, text: &str) -> Value {
    json!({
        "id": id,
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": [{ "type": "output_text", "text": text, "annotations": [] }],
    })
}

/// A signature that streamed fragments grew past the validated limit is dropped, so every stored
/// item can be parsed again on continuation.
pub(super) fn build_function_call_item(
    id: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
    thought_signature: Option<&str>,
) -> Value {
    let mut item = json!({
        "id": id,
        "type": "function_call",
        "status": "completed",
        "call_id": call_id,
        "name": name,
        "arguments": arguments,
    });
    attach_thought_signature(
        &mut item,
        thought_signature.filter(|s| is_valid_thought_signature(s)),
    );
    item
}

pub(super) fn build_output_items(text: &str, tool_calls: &[ToolCall]) -> Value {
    let mut items = Vec::with_capacity(tool_calls.len() + 1);
    if !text.is_empty() || tool_calls.is_empty() {
        items.push(build_message_item(
            &format!("msg_{}", Uuid::now_v7().simple()),
            text,
        ));
    }
    for tc in tool_calls {
        items.push(build_function_call_item(
            &format!("fc_{}", Uuid::now_v7().simple()),
            &tc.id,
            &tc.name,
            &tc.arguments,
            tc.thought_signature.as_deref(),
        ));
    }
    Value::Array(items)
}

pub(super) fn responses_tools_json(tools: &[ToolDefinition]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|t| {
                let mut obj = json!({ "type": "function", "name": t.name, "parameters": t.parameters });
                if let Some(desc) = &t.description {
                    obj["description"] = json!(desc);
                }
                if let Some(strict) = t.strict {
                    obj["strict"] = json!(strict);
                }
                obj
            })
            .collect(),
    )
}

pub(super) fn tool_choice_json(choice: Option<&ToolChoice>) -> Option<Value> {
    choice.map(|c| match c {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Named { name } => json!({ "type": "function", "name": name }),
    })
}

pub(super) fn text_format_json(rf: Option<&ResponseFormat>) -> Option<Value> {
    rf.map(|fmt| match fmt {
        ResponseFormat::JsonObject => json!({ "type": "json_object" }),
        ResponseFormat::JsonSchema(rs) => {
            let mut obj =
                json!({ "type": "json_schema", "name": rs.name, "schema": rs.schema, "strict": rs.strict });
            if let Some(desc) = &rs.description {
                obj["description"] = json!(desc);
            }
            obj
        }
    })
}
