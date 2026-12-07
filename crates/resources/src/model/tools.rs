//! Provider-neutral tool / function-calling types, validation, and delta assembly for
//! `/v1/chat/completions` passthrough across OpenAI, Anthropic, Gemini, Bedrock, and the fixture.

use std::collections::HashSet;

use kernel::{ApiError, ApiResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Maximum number of tool definitions permitted in one chat completion request.
pub const MAX_TOOLS: usize = 64;
/// Maximum byte length of a tool name, tool call id, or provider thought signature.
pub const MAX_TOOL_NAME_LEN: usize = 64;
pub const MAX_TOOL_CALL_ID_LEN: usize = 128;
pub const MAX_THOUGHT_SIG_LEN: usize = 16_384;

/// Function tool definition normalized from OpenAI's `tools[]` array.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinition {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

/// Normalized `tool_choice` directive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named { name: String },
}

/// A completed or historical assistant function call (`role: "assistant"`, `tool_calls[]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    /// Opaque provider signature (e.g. Gemini `thoughtSignature`) preserved across turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

/// Bundled optional tool, structured-output, and prompt-cache parameters forwarded into
/// `GenerateRequest`.
#[derive(Debug, Clone, Default)]
pub(crate) struct ToolParams {
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub response_format: Option<super::ResponseFormat>,
    pub cache: super::cache::CacheBreakpoints,
    pub sampling: super::sampling::SamplingParams,
}

/// One incremental tool-call chunk streamed by a model provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallDelta {
    pub index: usize,
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments_delta: String,
    pub thought_signature: Option<String>,
}

/// Valid function name: 1-64 ASCII letters, digits, `_`, or `-`.
pub fn is_valid_tool_name(name: &str) -> bool {
    (1..=MAX_TOOL_NAME_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Valid tool call id: 1-128 printable non-control ASCII characters.
pub fn is_valid_tool_call_id(id: &str) -> bool {
    (1..=MAX_TOOL_CALL_ID_LEN).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic())
}

/// Server-generated id that mandatory redaction can never match: the UUID hex written with the
/// letters `a` to `p`, so it has no digit, uppercase letter, `@`, `-`, or `.`. Keeps the hex
/// length and sort order.
pub(crate) fn generated_id(prefix: &str, id: Uuid) -> String {
    let letters = id
        .as_bytes()
        .iter()
        .flat_map(|b| [b >> 4, b & 15])
        .map(|nibble| char::from(b'a' + nibble));
    format!("{prefix}_{}", letters.collect::<String>())
}

/// Valid opaque provider thought signature: 1-16384 printable non-control ASCII characters.
pub fn is_valid_thought_signature(sig: &str) -> bool {
    (1..=MAX_THOUGHT_SIG_LEN).contains(&sig.len()) && sig.bytes().all(|b| b.is_ascii_graphic())
}

/// Validate normalized tool definitions and `tool_choice`, returning total serialized character
/// count so callers can include tool schemas in input size caps and token accounting.
pub fn validate_tools(
    tools: &[ToolDefinition],
    choice: Option<&ToolChoice>,
    max_chars: usize,
) -> ApiResult<usize> {
    if tools.len() > MAX_TOOLS {
        return Err(ApiError::validation(format!("At most {MAX_TOOLS} tools are allowed.")).field("/tools"));
    }
    let mut seen = HashSet::with_capacity(tools.len());
    let mut total_chars = 0usize;
    for t in tools {
        if !is_valid_tool_name(&t.name) {
            return Err(
                ApiError::validation("Tool names must be 1-64 ASCII letters, digits, '_' or '-'.")
                    .field("/tools"),
            );
        }
        if !seen.insert(t.name.as_str()) {
            return Err(ApiError::validation(format!("Duplicate tool name '{}'.", t.name)).field("/tools"));
        }
        if !t.parameters.is_object() {
            return Err(
                ApiError::validation("Each tool's parameters must be a JSON Schema object.").field("/tools"),
            );
        }
        let serialized = serde_json::to_string(&t.parameters).map_err(ApiError::internal)?;
        total_chars = total_chars
            .saturating_add(t.name.chars().count())
            .saturating_add(t.description.as_ref().map_or(0, |d| d.chars().count()))
            .saturating_add(serialized.chars().count());
        if total_chars > max_chars {
            return Err(ApiError::validation(format!(
                "Tool schemas exceed the {max_chars}-character input limit."
            ))
            .field("/tools"));
        }
    }
    if let Some(c) = choice {
        if tools.is_empty() {
            return Err(ApiError::validation("tool_choice requires at least one tool.").field("/tool_choice"));
        }
        if let ToolChoice::Named { name } = c
            && !seen.contains(name.as_str())
        {
            return Err(
                ApiError::validation(format!("tool_choice names unknown tool '{name}'."))
                    .field("/tool_choice"),
            );
        }
    }
    Ok(total_chars)
}

/// Append one streamed signature fragment. An invalid fragment, or a total over the cap, leaves an
/// empty string that stays empty, so survivors never join into a signature the provider did not
/// issue. Consumers drop an empty signature.
pub(crate) fn merge_signature_fragment(slot: &mut Option<String>, fragment: &str) {
    let invalid = slot.as_deref() == Some("") || !is_valid_thought_signature(fragment);
    let sig = slot.get_or_insert_default();
    if invalid || sig.len() + fragment.len() > MAX_THOUGHT_SIG_LEN {
        sig.clear();
    } else {
        sig.push_str(fragment);
    }
}

fn tool_slot(calls: &mut Vec<ToolCall>, index: usize) -> Option<&mut ToolCall> {
    if index >= MAX_TOOLS {
        return None;
    }
    if calls.len() <= index {
        calls.resize_with(index + 1, || ToolCall {
            id: String::new(),
            name: String::new(),
            arguments: String::new(),
            thought_signature: None,
        });
    }
    calls.get_mut(index)
}

/// Drop the whole signature of the call at `index`, now and for later fragments.
pub(crate) fn invalidate_signature(calls: &mut Vec<ToolCall>, index: usize) {
    if let Some(slot) = tool_slot(calls, index) {
        slot.thought_signature = Some(String::new());
    }
}

/// Merge a streaming `ToolCallDelta` into a positional `Vec<ToolCall>` accumulator.
/// Enforces a cap of `MAX_TOOLS` distinct indices so a malformed provider cannot allocate unboundedly.
pub fn merge_tool_delta(calls: &mut Vec<ToolCall>, delta: &ToolCallDelta) -> bool {
    let Some(slot) = tool_slot(calls, delta.index) else {
        return false;
    };
    if slot.id.is_empty()
        && let Some(id) = &delta.id
        && !id.is_empty()
    {
        slot.id = id.clone();
    }
    if slot.name.is_empty()
        && let Some(name) = &delta.name
        && !name.is_empty()
    {
        slot.name = name.clone();
    }
    slot.arguments.push_str(&delta.arguments_delta);
    if let Some(sig) = &delta.thought_signature
        && !sig.is_empty()
    {
        merge_signature_fragment(&mut slot.thought_signature, sig);
    }
    true
}

/// Parse a JSON arguments string into an object for providers that require structured `input`/`args`
/// (Anthropic, Gemini, Bedrock). Empty arguments become `{}`; non-object JSON wraps as `{"value": v}`.
/// Unparseable, over-nested, or reserved-key (`$serde_json::*`) arguments fail closed as
/// `ProviderError::not_sent` instead of silently replacing or re-parsing the argument object.
pub fn parse_arguments_object(raw: &str) -> Result<serde_json::Map<String, Value>, super::ProviderError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(serde_json::Map::new());
    }
    if has_reserved_serde_json_key(trimmed) {
        return Err(super::ProviderError::not_sent_with_fault(
            "tool arguments contain a reserved serde_json key",
            false,
        ));
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(other) => {
            let mut map = serde_json::Map::new();
            map.insert("value".into(), other);
            Ok(map)
        }
        Err(_) => Err(super::ProviderError::not_sent_with_fault(
            "tool arguments could not be represented as structured JSON",
            false,
        )),
    }
}

/// Maximum JSON container nesting permitted for caller-supplied gateway request bodies.
pub(crate) const MAX_RAW_JSON_DEPTH: usize = 64;

/// Validate UTF-8, enforce `max_depth` container nesting, and reject any object key (even
/// unicode-escaped) starting with `$serde_json::` before `serde_json::from_str` interprets
/// internal `raw_value` or `arbitrary_precision` sentinel keys.
pub(crate) fn check_raw_json_body(body: &[u8], max_depth: usize) -> kernel::ApiResult<&str> {
    let raw = std::str::from_utf8(body)
        .map_err(|_| kernel::ApiError::validation("Request body must be valid UTF-8."))?;
    let b = raw.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < b.len() {
        match b[i] {
            b'"' => {
                let start = i;
                let end = skip_json_string(b, i);
                i = end;
                let mut peek = end;
                while peek < b.len() && matches!(b[peek], b' ' | b'\t' | b'\r' | b'\n') {
                    peek += 1;
                }
                if b.get(peek) == Some(&b':')
                    && serde_json::from_str::<String>(&raw[start..end])
                        .is_ok_and(|k| k.starts_with("$serde_json::"))
                {
                    return Err(kernel::ApiError::validation(
                        "Request JSON contains a reserved key.",
                    ));
                }
            }
            b'{' | b'[' => {
                depth += 1;
                if depth > max_depth {
                    return Err(kernel::ApiError::validation(
                        "Request JSON nesting depth exceeds maximum allowed.",
                    ));
                }
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    Ok(raw)
}

/// Returns true if a valid JSON string contains any object key (even unicode-escaped) starting
/// with `$serde_json::`, preventing `serde_json::Value`'s `raw_value`/`arbitrary_precision`
/// deserializer from treating caller keys as internal sentinel tokens.
pub(crate) fn has_reserved_serde_json_key(raw: &str) -> bool {
    let b = raw.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'"' {
            let start = i;
            let end = skip_json_string(b, i);
            i = end;
            let mut peek = end;
            while peek < b.len() && matches!(b[peek], b' ' | b'\t' | b'\r' | b'\n') {
                peek += 1;
            }
            if b.get(peek) == Some(&b':')
                && serde_json::from_str::<String>(&raw[start..end])
                    .is_ok_and(|k| k.starts_with("$serde_json::"))
            {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

fn skip_json_string(b: &[u8], mut i: usize) -> usize {
    if i >= b.len() || b[i] != b'"' {
        return i;
    }
    i += 1;
    while i < b.len() {
        if b[i] == b'\\' {
            i = (i + 2).min(b.len());
        } else if b[i] == b'"' {
            return i + 1;
        } else {
            i += 1;
        }
    }
    i
}

/// Canonical decimal representation `(negative, significant_digits, base10_exponent)` for exact
/// equality comparison between a raw JSON number token and its `serde_json::Number` serialization.
fn canonical_decimal(tok: &str) -> Option<(bool, String, i128)> {
    let (neg, rest) = match tok.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, tok),
    };
    let (mantissa, exp_part) = match rest.find(['e', 'E']) {
        Some(idx) => (&rest[..idx], Some(&rest[idx + 1..])),
        None => (rest, None),
    };
    let mut exp: i128 = match exp_part {
        Some(e) => e.parse().ok()?,
        None => 0,
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    exp = exp.checked_sub(i128::try_from(frac_part.len()).ok()?)?;
    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Some((false, "0".into(), 0));
    }
    let without_trailing = trimmed.trim_end_matches('0');
    let trailing_zeros = trimmed.len() - without_trailing.len();
    exp = exp.checked_add(i128::try_from(trailing_zeros).ok()?)?;
    Some((neg, without_trailing.to_owned(), exp))
}

fn is_lossless_json_number(tok: &str) -> bool {
    if !tok.contains(['.', 'e', 'E']) {
        return tok.parse::<i64>().is_ok() || tok.parse::<u64>().is_ok();
    }
    let Ok(f) = tok.parse::<f64>() else {
        return false;
    };
    if !f.is_finite() {
        return false;
    }
    let rendered = f.to_string();
    match (canonical_decimal(tok), canonical_decimal(&rendered)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Returns true if a valid JSON string contains any numeric literal (integer, exponent, or
/// decimal) that would lose precision or fail range conversion if round-tripped through
/// `serde_json::Value` (`i64`/`u64`/`f64`) or Bedrock `Document`.
pub(crate) fn has_lossy_json_number(raw: &str) -> bool {
    let b = raw.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'"' => i = skip_json_string(b, i),
            b'-' | b'0'..=b'9' => {
                let start = i;
                while i < b.len() && !matches!(b[i], b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b':')
                {
                    i += 1;
                }
                if !is_lossless_json_number(&raw[start..i]) {
                    return true;
                }
            }
            _ => i += 1,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossy_number_detection_catches_overflow_exponents_and_400_digit_literals() {
        assert!(has_lossy_json_number(r#"{"id":18446744073709551617}"#));
        assert!(has_lossy_json_number(r#"{"id":18446744073709551617e0}"#));
        assert!(has_lossy_json_number(r#"{"id":18446744073709551617.0}"#));
        assert!(has_lossy_json_number(r#"{"id":-9223372036854775809}"#));
        let huge = format!(r#"{{"id":{}}}"#, "9".repeat(400));
        assert!(
            serde_json::from_str::<Value>(&huge).is_ok(),
            "400-digit JSON integer must pass Value validation under arbitrary_precision"
        );
        assert!(has_lossy_json_number(&huge));
        let deep = format!("{{\"x\":{}null{}}}", "[".repeat(130), "]".repeat(130));
        let deep_err = parse_arguments_object(&deep)
            .expect_err("over-nested JSON must fail closed instead of falling back to raw wrapper");
        assert!(!deep_err.target_fault);
        for hostile in [
            r#"{"$serde_json::private::RawValue":"{\"x\":1}"}"#,
            r#"{"$serde_json::private::Number":"123"}"#,
            r#"{"nested":{"\u0024serde_json::private::RawValue":"{\"x\":1}"}}"#,
        ] {
            assert!(has_reserved_serde_json_key(hostile), "must detect {hostile}");
            let host_err = parse_arguments_object(hostile)
                .expect_err(&format!("parse_arguments_object must reject {hostile}"));
            assert!(!host_err.target_fault, "reserved key must not fault target");
        }
        assert!(!has_lossy_json_number(r#"{"id":18446744073709551615}"#));
        assert!(!has_lossy_json_number(r#"{"id":-9223372036854775808}"#));
        assert!(!has_lossy_json_number(
            r#"{"price":3.14159,"exp":1e2,"zero":-0.0}"#
        ));
        assert!(!has_lossy_json_number(r#"{"id":"18446744073709551617e0"}"#));
    }

    #[test]
    fn merge_tool_delta_ignores_repeated_id_and_name_chunks() {
        let mut calls = Vec::new();
        assert!(merge_tool_delta(
            &mut calls,
            &ToolCallDelta {
                index: 0,
                id: Some("call_0".into()),
                name: Some("lookup".into()),
                arguments_delta: "{\"a\":".into(),
                thought_signature: None,
            }
        ));
        assert!(merge_tool_delta(
            &mut calls,
            &ToolCallDelta {
                index: 0,
                id: Some("call_0".into()),
                name: Some("lookup".into()),
                arguments_delta: "1}".into(),
                thought_signature: None,
            }
        ));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_0");
        assert_eq!(calls[0].name, "lookup");
        assert_eq!(calls[0].arguments, "{\"a\":1}");
    }
}
