//! Text blocks on `POST /v1/messages`: system prompts and `tool_result` content, with their
//! `cache_control` breakpoints.

use kernel::{ApiError, ApiResult};
use serde::Deserialize;
use serde_json::Value;

use super::cache::{self, Plan};
use crate::model::cache::SYSTEM_SEGMENT_SEPARATOR;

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

/// Prompt system text, then the request's system blocks. Unmarked blocks join by newlines as
/// before; a block with `cache_control` ends a segment, and segments join with a blank line.
/// Returns the joined text, the segments when any block is marked (empty otherwise), and how
/// many leading segments are the app prompt (0 or 1).
pub(super) fn parse_system(
    prompt: Option<String>,
    raw: Option<SystemPrompt>,
    plan: &mut Plan,
) -> ApiResult<(Option<String>, Vec<String>, usize)> {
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
    let system = (!parts.is_empty()).then(|| parts.join(SYSTEM_SEGMENT_SEPARATOR));
    Ok((
        system,
        if any_marked { parts } else { Vec::new() },
        prompt_segments,
    ))
}
