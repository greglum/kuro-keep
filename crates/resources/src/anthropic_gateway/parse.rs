//! Request body parsing, header checks, prompt resolution, and tool/message validation for
//! `POST /v1/messages`.

use axum::http::HeaderMap;
use kernel::{ApiError, ApiResult, config::Limits, sha256_hex};
use serde::Deserialize;
use serde_json::Value;

use super::{
    cache::{self, Plan},
    text::{RawTextBlock, SystemPrompt, extract_text_blocks, join_text, parse_system},
    tools::{AnthropicTool, AnthropicToolChoice, ParsedTools, parse_tools_and_choice},
};
use crate::{
    capabilities::{
        ProviderOptions,
        provider_options::{AnthropicOptions, Thinking},
    },
    model::{
        Message, Role, ToolCall,
        cache::CacheBreakpoints,
        tools::{
            MAX_RAW_JSON_DEPTH, MAX_TOOLS, check_raw_json_body, has_reserved_serde_json_key,
            is_valid_tool_call_id, is_valid_tool_name,
        },
    },
    openai_gateway::{
        parse::{KurokeepExt, resolve_model, resolve_prompt},
        tools::ToolPairingValidator,
    },
    prompts::runtime::RenderedPrompt,
    state::State,
};

const MAX_ANTHROPIC_VERSION_BYTES: usize = 32;
const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const SUPPORTED_ANTHROPIC_VERSIONS: &[&str] = &["2023-06-01"];

#[derive(Deserialize)]
struct MessagesBody {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    system: Option<SystemPrompt>,
    #[serde(default)]
    messages: Vec<AnthropicMsg>,
    #[serde(default)]
    tools: Option<Vec<AnthropicTool>>,
    #[serde(default)]
    tool_choice: Option<AnthropicToolChoice>,
    #[serde(default)]
    thinking: Option<Thinking>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    temperature: Option<Value>,
    #[serde(default)]
    top_p: Option<Value>,
    #[serde(default)]
    stop_sequences: Option<Value>,
    #[serde(default)]
    kurokeep: Option<KurokeepExt>,
    #[serde(
        default,
        rename = "kurogate",
        deserialize_with = "crate::openai_gateway::parse::retired_prompt_field"
    )]
    retired_prompt: bool,
    /// Automatic caching: a breakpoint on the last message.
    #[serde(default)]
    cache_control: Option<Value>,
}

#[derive(Deserialize)]
struct AnthropicMsg {
    role: String,
    content: AnthropicContent,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AnthropicContent {
    Text(String),
    Blocks(Vec<RawContentBlock>),
}

#[derive(Deserialize)]
struct RawContentBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    tool_use_id: Option<String>,
    #[serde(default)]
    content: Option<ToolResultContent>,
    #[serde(default)]
    cache_control: Option<Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ToolResultContent {
    Text(String),
    Blocks(Vec<RawTextBlock>),
}

pub(super) struct ParsedMessages {
    pub model: String,
    pub system: Option<String>,
    /// Tool, message, and system breakpoints; system ones are byte offsets in `system`.
    pub cache: CacheBreakpoints,
    pub messages: Vec<Message>,
    pub tools: Vec<crate::model::ToolDefinition>,
    pub tool_choice: Option<crate::model::ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub provider_options: Option<ProviderOptions>,
    pub max_tokens: u32,
    pub stream: bool,
    pub sampling: crate::model::sampling::SamplingParams,
}

impl ParsedMessages {
    pub(super) fn has_tool_history(&self) -> bool {
        Message::has_tool_history(&self.messages)
    }
}

/// Validate optional `anthropic-version` header against supported Anthropic protocol versions.
pub(super) fn validate_anthropic_version(headers: &HeaderMap) -> ApiResult<&'static str> {
    let mut selected: Option<&'static str> = None;
    for raw in headers.get_all("anthropic-version") {
        if selected.is_some() {
            return Err(ApiError::validation(
                "Duplicate anthropic-version headers are not allowed.",
            ));
        }
        let s = raw
            .to_str()
            .map_err(|_| ApiError::validation("anthropic-version must be printable ASCII."))?;
        if !(1..=MAX_ANTHROPIC_VERSION_BYTES).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ApiError::validation(
                "anthropic-version must be 1 to 32 printable non-control ASCII characters.",
            ));
        }
        let Some(&ver) = SUPPORTED_ANTHROPIC_VERSIONS.iter().find(|&&v| v == s) else {
            return Err(ApiError::validation(format!(
                "Unsupported anthropic-version '{s}'; supported versions: {}.",
                SUPPORTED_ANTHROPIC_VERSIONS.join(", ")
            )));
        };
        selected = Some(ver);
    }
    Ok(selected.unwrap_or(DEFAULT_ANTHROPIC_VERSION))
}

fn parse_user_blocks(
    blocks: Vec<RawContentBlock>,
    pairing: &mut ToolPairingValidator,
    out: &mut Vec<Message>,
    plan: &mut Plan,
    pointer: &str,
) -> ApiResult<()> {
    if blocks.is_empty() {
        return Err(ApiError::validation("Message content blocks must not be empty.").field("messages"));
    }
    let mut text_buf = String::new();
    let mut saw_text = false;
    let mut saw_tool_result = false;
    let mut text_mark: Option<String> = None;
    for (i, b) in blocks.into_iter().enumerate() {
        let mark_pointer = || format!("{pointer}/{i}/cache_control");
        let marked = cache::parse(b.cache_control.as_ref());
        match b.kind.as_str() {
            "text" => {
                let Some(text) = b.text else {
                    return Err(
                        ApiError::validation("Text content block requires a text field.").field("messages")
                    );
                };
                saw_text = true;
                if marked {
                    text_mark = Some(mark_pointer());
                }
                join_text(&mut text_buf, &text);
            }
            "tool_result" => {
                if saw_text {
                    return Err(ApiError::validation(
                        "tool_result blocks must precede text blocks in a user message.",
                    )
                    .field("messages"));
                }
                saw_tool_result = true;
                let Some(tool_use_id) = b.tool_use_id else {
                    return Err(
                        ApiError::validation("tool_result blocks require tool_use_id.").field("messages")
                    );
                };
                let (content, inner_marked) = match b.content {
                    None => (String::new(), false),
                    Some(ToolResultContent::Text(s)) => (s, false),
                    Some(ToolResultContent::Blocks(parts)) => extract_text_blocks(
                        parts,
                        "Only text blocks are supported inside tool_result content.",
                        "messages",
                    )?,
                };
                let canonical_name = pairing.on_tool(&tool_use_id, None)?;
                if marked || inner_marked {
                    plan.message(out.len(), &mark_pointer())?;
                }
                out.push(Message {
                    role: Role::Tool,
                    content,
                    tool_calls: Vec::new(),
                    tool_call_id: Some(tool_use_id),
                    tool_name: Some(canonical_name),
                });
            }
            "tool_use" => {
                return Err(
                    ApiError::validation("tool_use blocks are not allowed inside user messages.")
                        .field("messages"),
                );
            }
            other => {
                return Err(ApiError::validation(format!(
                    "Unsupported content block type '{other}'; only text and tool_result blocks are supported in user messages."
                ))
                .field("messages"));
            }
        }
    }
    if saw_text || !saw_tool_result {
        pairing.on_non_tool_turn()?;
        if let Some(p) = text_mark {
            plan.message(out.len(), &p)?;
        }
        out.push(Message::text(Role::User, text_buf));
    }
    Ok(())
}

fn parse_assistant_blocks(
    blocks: Vec<RawContentBlock>,
    pairing: &mut ToolPairingValidator,
    out: &mut Vec<Message>,
    plan: &mut Plan,
    pointer: &str,
) -> ApiResult<()> {
    if blocks.is_empty() {
        return Err(ApiError::validation("Message content blocks must not be empty.").field("messages"));
    }
    let mut text_buf = String::new();
    let mut tool_calls = Vec::new();
    let mut mark: Option<String> = None;
    for (i, b) in blocks.into_iter().enumerate() {
        let mark_pointer = || format!("{pointer}/{i}/cache_control");
        if cache::parse(b.cache_control.as_ref()) {
            mark = Some(mark_pointer());
        }
        match b.kind.as_str() {
            "text" => {
                let Some(text) = b.text else {
                    return Err(
                        ApiError::validation("Text content block requires a text field.").field("messages")
                    );
                };
                join_text(&mut text_buf, &text);
            }
            "tool_use" => {
                if tool_calls.len() >= MAX_TOOLS {
                    return Err(
                        ApiError::validation("Too many tool_use blocks on one assistant message.")
                            .field("messages"),
                    );
                }
                let Some(id) = b.id else {
                    return Err(ApiError::validation("tool_use blocks require id.").field("messages"));
                };
                let Some(name) = b.name else {
                    return Err(ApiError::validation("tool_use blocks require name.").field("messages"));
                };
                if !is_valid_tool_call_id(&id) {
                    return Err(ApiError::validation("Invalid tool_use id.").field("messages"));
                }
                if !is_valid_tool_name(&name) {
                    return Err(ApiError::validation("Invalid tool_use name.").field("messages"));
                }
                let Some(input) = b.input else {
                    return Err(
                        ApiError::validation("tool_use blocks require an input object.").field("messages")
                    );
                };
                if !input.is_object() {
                    return Err(
                        ApiError::validation("tool_use input must be a JSON object.").field("messages")
                    );
                }
                let arguments = serde_json::to_string(&input).map_err(ApiError::internal)?;
                if has_reserved_serde_json_key(&arguments) {
                    return Err(
                        ApiError::validation("tool_use input contains a reserved key.").field("messages")
                    );
                }
                tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments,
                    thought_signature: None,
                });
            }
            "tool_result" => {
                return Err(ApiError::validation(
                    "tool_result blocks are not allowed inside assistant messages.",
                )
                .field("messages"));
            }
            other => {
                return Err(ApiError::validation(format!(
                    "Unsupported content block type '{other}'; only text and tool_use blocks are supported in assistant messages."
                ))
                .field("messages"));
            }
        }
    }
    pairing.on_assistant(&tool_calls)?;
    if let Some(p) = mark {
        plan.message(out.len(), &p)?;
    }
    out.push(Message {
        role: Role::Assistant,
        content: text_buf,
        tool_calls,
        tool_call_id: None,
        tool_name: None,
    });
    Ok(())
}

pub(super) async fn parse_and_prepare(
    state: &State,
    app_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<ParsedMessages> {
    let raw_str = check_raw_json_body(body, MAX_RAW_JSON_DEPTH)?;
    let mut raw: MessagesBody =
        serde_json::from_str(raw_str).map_err(|_| ApiError::validation("Invalid JSON body for messages."))?;
    let rendered = resolve_prompt(state, app_id, headers, raw.kurokeep.take(), raw.retired_prompt).await?;
    parse_body(raw, rendered, &state.kernel.config.limits)
}

/// Everything after prompt resolution, which is the only step that needs the database.
fn parse_body(
    raw: MessagesBody,
    rendered: Option<RenderedPrompt>,
    limits: &Limits,
) -> ApiResult<ParsedMessages> {
    let (prompt_sys, prompt_usr, default_model, default_max) = match rendered {
        Some(p) => (p.system, p.user, p.default_model, p.default_max_tokens),
        None => (None, None, None, None),
    };

    let model = resolve_model(raw.model, default_model)?;

    let max_tokens = raw
        .max_tokens
        .or(default_max)
        .ok_or_else(|| ApiError::validation("max_tokens is required.").field("max_tokens"))?;
    if max_tokens == 0 || max_tokens > limits.model_max_output_tokens {
        return Err(ApiError::validation(format!(
            "max_tokens must be between 1 and {}.",
            limits.model_max_output_tokens
        ))
        .field("max_tokens")
        .fix("Lower max_tokens or raise [limits].model_max_output_tokens in server config."));
    }

    // Anthropic reads breakpoints in prompt order: tools, system, then messages.
    let mut plan = Plan::default();
    let ParsedTools {
        tools,
        choice: tool_choice,
        parallel: parallel_tool_calls,
        chars: tool_chars,
    } = parse_tools_and_choice(
        raw.tools,
        raw.tool_choice,
        limits.model_max_input_chars,
        &mut plan,
    )?;

    let system = parse_system(prompt_sys, raw.system, &mut plan)?;

    let mut messages: Vec<Message> = prompt_usr
        .map(|content| Message::text(Role::User, content))
        .into_iter()
        .collect();
    let mut pairing = ToolPairingValidator::default();
    for (mi, m) in raw.messages.into_iter().enumerate() {
        let pointer = format!("/messages/{mi}/content");
        match m.role.as_str() {
            "user" => match m.content {
                AnthropicContent::Text(s) => {
                    pairing.on_non_tool_turn()?;
                    messages.push(Message::text(Role::User, s));
                }
                AnthropicContent::Blocks(blocks) => {
                    parse_user_blocks(blocks, &mut pairing, &mut messages, &mut plan, &pointer)?;
                }
            },
            "assistant" => match m.content {
                AnthropicContent::Text(s) => {
                    pairing.on_assistant(&[])?;
                    messages.push(Message::text(Role::Assistant, s));
                }
                AnthropicContent::Blocks(blocks) => {
                    parse_assistant_blocks(blocks, &mut pairing, &mut messages, &mut plan, &pointer)?;
                }
            },
            _ => {
                return Err(
                    ApiError::validation("Unsupported message role; use user or assistant.")
                        .field("messages"),
                );
            }
        }
    }
    pairing.finish()?;
    if let Some(last) = messages.len().checked_sub(1)
        && cache::parse(raw.cache_control.as_ref())
    {
        plan.message(last, "/cache_control")?;
    }

    if messages.is_empty() || messages.len() > limits.model_max_items {
        return Err(ApiError::validation(format!(
            "Send 1 to {} normalized messages.",
            limits.model_max_items
        ))
        .field("messages"));
    }

    let msg_chars = messages.iter().map(Message::char_count).sum::<usize>()
        + system.as_ref().map_or(0, |s| s.chars().count())
        + tool_chars;
    if msg_chars > limits.model_max_input_chars {
        return Err(ApiError::validation(format!(
            "Keep message and schema text within {} characters total.",
            limits.model_max_input_chars
        ))
        .field("messages"));
    }

    let sampling = crate::model::sampling::SamplingParams {
        temperature: crate::model::sampling::parse_temperature(raw.temperature)?,
        top_p: crate::model::sampling::parse_top_p(raw.top_p)?,
        stop: crate::model::sampling::parse_stop(raw.stop_sequences, "stop_sequences")?,
    };
    let provider_options = raw.thinking.map(|t| ProviderOptions {
        anthropic: Some(AnthropicOptions { thinking: Some(t) }),
        ..Default::default()
    });

    Ok(ParsedMessages {
        model,
        system,
        cache: plan.cache,
        messages,
        tools,
        tool_choice,
        parallel_tool_calls,
        provider_options,
        max_tokens,
        stream: raw.stream,
        sampling,
    })
}

/// The Idempotency-Key hash: the request as main hashed it before breakpoints were forwarded.
/// Breakpoints are left out, since they change what a call costs, not what it answers, and the
/// system text does not depend on them, so a retry that adds or drops marks replays.
pub(super) fn request_hash(anthropic_version: &str, parsed: &ParsedMessages) -> ApiResult<String> {
    let bytes = serde_json::to_vec(&(
        "anthropic.messages.v1",
        anthropic_version,
        &parsed.model,
        &parsed.system,
        &parsed.messages,
        &parsed.tools,
        &parsed.tool_choice,
        parsed.parallel_tool_calls,
        &parsed.provider_options,
        parsed.max_tokens,
        parsed.stream,
    ))
    .map_err(ApiError::internal)?;
    let bytes = crate::model::sampling::merge_hash(bytes, &parsed.sampling)?;
    Ok(sha256_hex(bytes))
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod cache_tests;
