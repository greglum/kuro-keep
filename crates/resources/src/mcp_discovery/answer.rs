//! Reading what an upstream sent: one JSON-RPC answer, as JSON or in an event stream, and the
//! bounded fields of a tool. All of it is untrusted, and only the fields of [`Tool`] are kept.

use reqwest::header::HeaderValue;
use serde::Serialize;
use serde_json::{Map, Value};

use super::Failure;
use crate::model::tools::{MAX_RAW_JSON_DEPTH, check_raw_json_body};

/// The 2025-11-25 length; any visible ASCII is taken, since earlier revisions set no name rule.
const MAX_NAME_BYTES: usize = 128;
pub(super) const MAX_DESCRIPTION_BYTES: usize = 8 << 10;
const MAX_SCHEMA_BYTES: usize = 64 << 10;
const MAX_TITLE_BYTES: usize = 1 << 10;
const MAX_ANNOTATIONS_BYTES: usize = 8 << 10;

/// Every field is serialized, so the credential echo check (`mentions`) covers all of them.
#[derive(Debug, Serialize)]
pub(crate) struct Tool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
}

impl Tool {
    /// Too long is refused, not cut: a shortened description or schema would be another tool.
    pub fn read(raw: &Value) -> Result<Self, Failure> {
        let name = raw["name"].as_str().ok_or(Failure::Tool)?;
        if !(1..=MAX_NAME_BYTES).contains(&name.len()) || !name.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Failure::Tool);
        }
        let description = match &raw["description"] {
            Value::Null => None,
            Value::String(d) if d.len() <= MAX_DESCRIPTION_BYTES && !d.chars().any(hidden) => Some(d.clone()),
            _ => return Err(Failure::Tool),
        };
        let title = match &raw["title"] {
            Value::Null => None,
            Value::String(t) if t.len() <= MAX_TITLE_BYTES && !t.chars().any(hidden) => Some(t.clone()),
            _ => return Err(Failure::Tool),
        };
        let input_schema = raw["inputSchema"].clone();
        if !input_schema.is_object() || size(&input_schema) > MAX_SCHEMA_BYTES {
            return Err(Failure::Tool);
        }
        let annotations = match &raw["annotations"] {
            Value::Null => None,
            a @ Value::Object(_) if size(a) <= MAX_ANNOTATIONS_BYTES => Some(a.clone()),
            _ => return Err(Failure::Tool),
        };
        Ok(Self {
            name: name.to_owned(),
            title,
            description,
            input_schema,
            annotations,
        })
    }
}

fn size(v: &Value) -> usize {
    serde_json::to_string(v).map_or(usize::MAX, |s| s.len())
}

/// A control character other than the ones that lay out text.
fn hidden(c: char) -> bool {
    c.is_control() && !matches!(c, '\n' | '\r' | '\t')
}

/// Whether the tools repeat the bearer credential, which an upstream that echoes its request
/// would show to an operator who may not read it.
pub(super) fn mentions(answer: &impl Serialize, credential: &HeaderValue) -> bool {
    let Some(secret) = credential.to_str().ok().and_then(|v| v.strip_prefix("Bearer ")) else {
        return true;
    };
    // Compared as JSON text, where both sides are escaped the same way.
    let (Ok(text), Ok(quoted)) = (serde_json::to_string(answer), serde_json::to_string(secret)) else {
        return true;
    };
    text.contains(quoted.trim_matches('"'))
}

/// The result in a body that is one JSON-RPC answer.
pub(super) fn json(bytes: &[u8], id: u64) -> Result<Value, Failure> {
    result(message(bytes)?, id)
}

/// The result in the first event that answers `id`. Earlier notifications, requests and empty
/// priming events are skipped; an event cut off before its blank line is not read.
pub(super) fn event_stream(bytes: &[u8], id: u64) -> Result<Value, Failure> {
    let text = std::str::from_utf8(bytes).map_err(|_| Failure::Malformed)?;
    let mut data = String::new();
    for line in text.split_inclusive('\n') {
        let Some(line) = line.strip_suffix('\n') else {
            break;
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(part) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(part.strip_prefix(' ').unwrap_or(part));
        } else if line.is_empty() && !data.is_empty() {
            let m = message(data.as_bytes())?;
            if !m.contains_key("method") {
                return result(m, id);
            }
            data.clear();
        }
    }
    Err(Failure::Malformed)
}

/// One JSON object, with the depth and reserved-key checks made before it is parsed.
fn message(bytes: &[u8]) -> Result<Map<String, Value>, Failure> {
    let raw = check_raw_json_body(bytes, MAX_RAW_JSON_DEPTH).map_err(|_| Failure::Malformed)?;
    serde_json::from_str(raw).map_err(|_| Failure::Malformed)
}

/// The result of the answer to `id`. An error's code and text are the upstream's: not kept.
fn result(mut m: Map<String, Value>, id: u64) -> Result<Value, Failure> {
    if m.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || m.get("id") != Some(&Value::from(id)) {
        return Err(Failure::Malformed);
    }
    match (m.remove("result"), m.remove("error")) {
        (None, Some(_)) => Err(Failure::RpcError),
        (Some(r), None) if r.is_object() => Ok(r),
        _ => Err(Failure::Malformed),
    }
}
