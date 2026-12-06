//! Text blocks on `POST /v1/messages`: system prompts and `tool_result` content, with their
//! `cache_control` breakpoints.

use kernel::{ApiError, ApiResult};
use serde::Deserialize;
use serde_json::Value;

use super::cache::{self, Plan};

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum SystemPrompt {
    Text(String),
    Blocks(Vec<RawTextBlock>),
}

#[derive(Deserialize)]
pub(super) struct RawTextBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    cache_control: Option<Value>,
}

pub(super) fn join_text(out: &mut String, part: &str) {
    if !out.is_empty() && !part.is_empty() {
        out.push('\n');
    }
    out.push_str(part);
}

/// The blocks' text joined by newlines, and whether any block has `cache_control`.
pub(super) fn extract_text_blocks(
    blocks: Vec<RawTextBlock>,
    unsupported_msg: &str,
    err_field: &'static str,
) -> ApiResult<(String, bool)> {
    let mut out = String::new();
    let mut marked = false;
    for b in blocks {
        if b.kind != "text" {
            return Err(ApiError::validation(unsupported_msg).field(err_field));
        }
        marked |= cache::parse(b.cache_control.as_ref());
        let Some(text) = b.text else {
            return Err(ApiError::validation("Text block requires a text field.").field(err_field));
        };
        join_text(&mut out, &text);
    }
    Ok((out, marked))
}

/// Prompt system text and the request's system blocks, joined as before breakpoints existed:
/// the app prompt, a blank line, then the blocks joined by newlines. Each marked block adds a
/// breakpoint at the byte offset where it ends in that text; marks never change the text.
pub(super) fn parse_system(
    prompt: Option<String>,
    raw: Option<SystemPrompt>,
    plan: &mut Plan,
) -> ApiResult<Option<String>> {
    let blocks = match raw {
        None => Vec::new(),
        Some(SystemPrompt::Text(s)) => vec![RawTextBlock {
            kind: "text".to_owned(),
            text: Some(s),
            cache_control: None,
        }],
        Some(SystemPrompt::Blocks(blocks)) => blocks,
    };
    // Block text starts after the app prompt and its blank line.
    let start = prompt.as_ref().map_or(0, |p| p.len() + 2);
    let mut text = String::new();
    for (i, b) in blocks.into_iter().enumerate() {
        if b.kind != "text" {
            return Err(ApiError::validation("Only text system blocks are supported.").field("system"));
        }
        let marked = cache::parse(b.cache_control.as_ref());
        let Some(part) = b.text else {
            return Err(ApiError::validation("Text block requires a text field.").field("system"));
        };
        join_text(&mut text, &part);
        if marked && !text.is_empty() {
            plan.system(start + text.len(), &format!("/system/{i}/cache_control"))?;
        }
    }
    let mut parts: Vec<String> = prompt.into_iter().collect();
    if !text.is_empty() {
        parts.push(text);
    }
    Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
}
