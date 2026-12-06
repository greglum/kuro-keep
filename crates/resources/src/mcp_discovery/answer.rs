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
    result(streamed(bytes)?, id)
}

/// An answer whose error is read, not refused: what the version probe classifies.
#[derive(Debug)]
pub(super) enum Reply {
    Result(Value),
    /// A JSON-RPC error. `own` when it carries this request's id rather than `null`. Its
    /// `message` is never kept.
    Error {
        code: i64,
        data: Value,
        own: bool,
    },
}

/// The answer to `id` in a body of `media`, as JSON or an event stream.
pub(super) fn reply(media: Option<&str>, bytes: &[u8], id: u64) -> Result<Reply, Failure> {
    let mut m = match media {
        Some("application/json") => message(bytes)?,
        Some("text/event-stream") => streamed(bytes)?,
        _ => return Err(Failure::Malformed),
    };
    let own = m.get("id") == Some(&Value::from(id));
    let null = matches!(m.get("id"), None | Some(Value::Null));
    if m.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || !(own || null) {
        return Err(Failure::Malformed);
    }
    match (m.remove("result"), m.remove("error")) {
        (Some(r), None) if own && r.is_object() => Ok(Reply::Result(r)),
        // Only a well-formed error counts: an integer `code` and a string `message`.
        (None, Some(mut e)) => {
            let code = e["code"].as_i64().ok_or(Failure::Malformed)?;
            if !e["message"].is_string() {
                return Err(Failure::Malformed);
            }
            Ok(Reply::Error {
                code,
                data: e["data"].take(),
                own,
            })
        }
        _ => Err(Failure::Malformed),
    }
}

/// Whether a body of `media` holds a JSON-RPC answer at all, well-formed or not: a `jsonrpc`
/// member with a `result` or an `error`. A web server's own JSON 404 page has none of these.
pub(super) fn is_response(media: Option<&str>, bytes: &[u8]) -> bool {
    let m = match media {
        Some("application/json") => message(bytes),
        Some("text/event-stream") => streamed(bytes),
        _ => return false,
    };
    m.is_ok_and(|m| m.contains_key("jsonrpc") && (m.contains_key("result") || m.contains_key("error")))
}

/// The first message in an event stream that is not a notification or request.
fn streamed(bytes: &[u8]) -> Result<Map<String, Value>, Failure> {
    for data in events(bytes)?.0 {
        let m = message(data.as_bytes())?;
        if !m.contains_key("method") {
            return Ok(m);
        }
    }
    Err(Failure::Malformed)
}

/// The raw text of the one JSON-RPC answer in a body of `media`: all of a JSON body, or the one
/// event of a stream that is not a notification or request. `None` for a stream with no answer
/// or more than one, one that ends inside an event, or one with an event that is not an object.
pub(super) fn sole_response(media: Option<&str>, bytes: &[u8]) -> Option<String> {
    match media {
        Some("application/json") => std::str::from_utf8(bytes).ok().map(str::to_owned),
        Some("text/event-stream") => {
            let (events, ended) = events(bytes).ok()?;
            let mut found = None;
            for data in events {
                let m = message(data.as_bytes()).ok()?;
                if !m.contains_key("method") && found.replace(data).is_some() {
                    return None;
                }
            }
            found.filter(|_| ended)
        }
        _ => None,
    }
}

/// The `data` of each complete event in a stream, in order, and whether the stream ended between
/// events rather than inside one. Empty priming events are skipped.
fn events(bytes: &[u8]) -> Result<(Vec<String>, bool), Failure> {
    let text = std::str::from_utf8(bytes).map_err(|_| Failure::Malformed)?;
    let (mut events, mut data) = (Vec::new(), String::new());
    for line in text.split_inclusive('\n') {
        let Some(line) = line.strip_suffix('\n') else {
            return Ok((events, false));
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(part) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(part.strip_prefix(' ').unwrap_or(part));
        } else if line.is_empty() && !data.is_empty() {
            events.push(std::mem::take(&mut data));
        }
    }
    Ok((events, data.is_empty()))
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
