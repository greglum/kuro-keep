//! Tool definitions and `tool_choice` parsing for `POST /v1/messages`.

use kernel::{ApiError, ApiResult};
use serde::Deserialize;
use serde_json::Value;

use super::cache::{self, Plan};
use crate::model::{ToolChoice, ToolDefinition, tools::validate_tools};

#[derive(Deserialize)]
pub(super) struct AnthropicTool {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    name: String,
    #[serde(default)]
    description: Option<String>,
    input_schema: Value,
    #[serde(default)]
    cache_control: Option<Value>,
}

#[derive(Deserialize)]
pub(super) struct AnthropicToolChoice {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    disable_parallel_tool_use: Option<bool>,
}

pub(super) struct ParsedTools {
    pub tools: Vec<ToolDefinition>,
    pub choice: Option<ToolChoice>,
    pub parallel: Option<bool>,
    pub chars: usize,
}

pub(super) fn parse_tools_and_choice(
    raw_tools: Option<Vec<AnthropicTool>>,
    raw_choice: Option<AnthropicToolChoice>,
    max_chars: usize,
    plan: &mut Plan,
) -> ApiResult<ParsedTools> {
    let mut tools = Vec::new();
    if let Some(list) = raw_tools {
        for (i, t) in list.into_iter().enumerate() {
            if let Some(kind) = t.kind.as_deref()
                && kind != "custom"
            {
                return Err(
                    ApiError::validation("Only tools with type 'custom' are supported.").field("tools"),
                );
            }
            let pointer = || format!("/tools/{i}/cache_control");
            if cache::parse(t.cache_control.as_ref(), pointer)? {
                plan.tool(i, &pointer())?;
            }
            tools.push(ToolDefinition {
                name: t.name,
                description: t.description,
                parameters: t.input_schema,
                strict: None,
            });
        }
    }
    let (tool_choice, parallel_tool_calls) = match raw_choice {
        None => (None, None),
        Some(tc) => {
            let parallel = tc.disable_parallel_tool_use.map(|d| !d);
            let choice = match tc.kind.as_str() {
                "auto" => {
                    if tc.name.is_some() {
                        return Err(ApiError::validation(
                            "tool_choice.name is only allowed when type is 'tool'.",
                        )
                        .field("tool_choice"));
                    }
                    ToolChoice::Auto
                }
                "any" => {
                    if tc.name.is_some() {
                        return Err(ApiError::validation(
                            "tool_choice.name is only allowed when type is 'tool'.",
                        )
                        .field("tool_choice"));
                    }
                    ToolChoice::Required
                }
                "none" => {
                    if tc.name.is_some() {
                        return Err(ApiError::validation(
                            "tool_choice.name is only allowed when type is 'tool'.",
                        )
                        .field("tool_choice"));
                    }
                    ToolChoice::None
                }
                "tool" => {
                    let Some(name) = tc.name.filter(|n| !n.is_empty()) else {
                        return Err(ApiError::validation(
                            "tool_choice with type 'tool' requires a non-empty name.",
                        )
                        .field("tool_choice"));
                    };
                    ToolChoice::Named { name }
                }
                _ => {
                    return Err(ApiError::validation(
                        "tool_choice.type must be 'auto', 'any', 'none', or 'tool'.",
                    )
                    .field("tool_choice"));
                }
            };
            (Some(choice), parallel)
        }
    };
    let chars = validate_tools(&tools, tool_choice.as_ref(), max_chars)?;
    Ok(ParsedTools {
        tools,
        choice: tool_choice,
        parallel: parallel_tool_calls,
        chars,
    })
}
