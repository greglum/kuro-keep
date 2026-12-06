//! Text blocks on `POST /v1/messages`: system prompts and `tool_result` content, with their
//! `cache_control` breakpoints.

use kernel::{ApiError, ApiResult};
use serde::Deserialize;
use serde_json::Value;

use super::cache::{self, Plan};
use crate::model::cache::join_system_segments;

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
/// the app prompt, a blank line, then the blocks joined by newlines. A block with
/// `cache_control` ends a segment. Returns the joined text, and when any block is marked, the
/// segments and the separator after each one (empty otherwise).
pub(super) fn parse_system(
    prompt: Option<String>,
    raw: Option<SystemPrompt>,
    plan: &mut Plan,
) -> ApiResult<(Option<String>, Vec<String>, Vec<&'static str>)> {
    let mut parts: Vec<String> = prompt.into_iter().collect();
    let prompt_segments = parts.len();
    let blocks = match raw {
        None => Vec::new(),
        Some(SystemPrompt::Text(s)) => vec![RawTextBlock {
            kind: "text".to_owned(),
            text: Some(s),
            cache_control: None,
        }],
        Some(SystemPrompt::Blocks(blocks)) => blocks,
    };
    let mut current = String::new();
    let mut any_marked = false;
    for (i, b) in blocks.into_iter().enumerate() {
        if b.kind != "text" {
            return Err(ApiError::validation("Only text system blocks are supported.").field("system"));
        }
        let pointer = || format!("/system/{i}/cache_control");
        let marked = cache::parse(b.cache_control.as_ref());
        let Some(text) = b.text else {
            return Err(ApiError::validation("Text block requires a text field.").field("system"));
        };
        join_text(&mut current, &text);
        if marked && !current.is_empty() {
            any_marked = true;
            plan.system_segment(parts.len(), &pointer())?;
            parts.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    // A blank line after the app prompt; a newline between block segments, as `join_text` joins
    // the blocks inside one segment.
    let separators: Vec<&'static str> = (1..parts.len())
        .map(|next| if next == prompt_segments { "\n\n" } else { "\n" })
        .collect();
    let system = (!parts.is_empty()).then(|| join_system_segments(&parts, &separators, &[]).0);
    Ok(if any_marked {
        (system, parts, separators)
    } else {
        (system, Vec::new(), Vec::new())
    })
}
