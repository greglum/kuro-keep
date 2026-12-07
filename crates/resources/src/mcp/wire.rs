//! The two MCP wire formats served on `POST /mcp`.
//!
//! Legacy `2025-03-26` uses the `initialize` handshake and keeps its exact responses. Modern
//! `2026-07-28` carries the protocol version and client capabilities in every request's
//! `params._meta` and mirrors the version, method, and target name in HTTP headers. A request
//! with any modern marker is checked as modern; a missing header never sends it down the legacy
//! path. All checks here run before any tool, query, or paid work starts.

use axum::{
    Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use kernel::api_key::mcp_modern_headers;
use serde_json::{Map, Value, json};

use super::tools::RpcErr;

pub(crate) const LEGACY_VERSION: &str = "2025-03-26";
pub(crate) const MODERN_VERSION: &str = "2026-07-28";
pub(crate) const HEADER_PROTOCOL: &str = "mcp-protocol-version";
const HEADER_METHOD: &str = "mcp-method";
pub(crate) const HEADER_NAME: &str = "mcp-name";
/// Every revision this endpoint serves. `server/discover` and `-32022` both report this list.
const SUPPORTED: [&str; 2] = [MODERN_VERSION, LEGACY_VERSION];
const META_PREFIX: &str = "io.modelcontextprotocol/";
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
const SENTINEL_PREFIX: &str = "=?base64?";
const SENTINEL_SUFFIX: &str = "?=";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Era {
    Legacy,
    Modern,
}

/// A modern request refused before dispatch. Messages name the field, never its value.
#[derive(Debug)]
pub(crate) struct Refusal {
    code: i64,
    message: &'static str,
    data: Option<Value>,
}

impl Refusal {
    fn mismatch(message: &'static str) -> Self {
        Self {
            code: -32020,
            message,
            data: None,
        }
    }

    fn unsupported(requested: &str) -> Self {
        Self {
            code: -32022,
            message: "Unsupported protocol version",
            data: Some(json!({ "requested": requested, "supported": SUPPORTED })),
        }
    }

    fn invalid(message: &'static str) -> Self {
        Self {
            code: -32602,
            message,
            data: None,
        }
    }

    pub(crate) fn into_response(self, era: Era, id: Option<Value>) -> Response {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(data) = self.data {
            error["data"] = data;
        }
        (StatusCode::BAD_REQUEST, Json(error_body(era, id, error))).into_response()
    }
}

/// Modern when the body carries reserved `io.modelcontextprotocol/*` metadata or the headers
/// are modern ([`mcp_modern_headers`]: a mirrored method or name, or a non-handshake version).
pub(crate) fn classify(headers: &HeaderMap, params: &Value) -> Era {
    let meta_marked = params
        .get("_meta")
        .and_then(Value::as_object)
        .is_some_and(|m| m.keys().any(|k| k.starts_with(META_PREFIX)));
    if meta_marked || mcp_modern_headers(headers) {
        Era::Modern
    } else {
        Era::Legacy
    }
}

/// The single value of a mirrored header. A repeated header or one that is not visible ASCII is
/// ambiguous and refused.
fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, Refusal> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(Refusal::mismatch("Header mismatch: repeated MCP header."));
    }
    first
        .to_str()
        .map(Some)
        .map_err(|_| Refusal::mismatch("Header mismatch: malformed MCP header."))
}

/// Decode the Base64 sentinel form (`=?base64?...?=`) of `Mcp-Name`; other values are literal.
fn decode_name(raw: &str) -> Result<String, Refusal> {
    let Some(inner) = raw
        .strip_prefix(SENTINEL_PREFIX)
        .and_then(|r| r.strip_suffix(SENTINEL_SUFFIX))
    else {
        return Ok(raw.to_owned());
    };
    let bad = || Refusal::mismatch("Header mismatch: malformed Mcp-Name encoding.");
    let bytes = B64.decode(inner).map_err(|_| bad())?;
    String::from_utf8(bytes).map_err(|_| bad())
}

/// The `Mcp-Name` value a client sends for `name`: the name itself when it is a plain header
/// value, otherwise the Base64 sentinel form. Non-ASCII, control characters, leading or trailing
/// whitespace, and a value shaped like the sentinel are all encoded (2026-07-28 Streamable HTTP,
/// Value Encoding).
pub(crate) fn encode_name(name: &str) -> String {
    let plain = !name.is_empty()
        && name
            .bytes()
            .all(|b| b == b' ' || b == b'\t' || b.is_ascii_graphic())
        && name.trim() == name
        && !(name.starts_with(SENTINEL_PREFIX) && name.ends_with(SENTINEL_SUFFIX));
    if plain {
        return name.to_owned();
    }
    format!("{SENTINEL_PREFIX}{}{SENTINEL_SUFFIX}", B64.encode(name))
}

/// The body field `Mcp-Name` mirrors, if the method has one.
fn name_field(method: &str) -> Option<&'static str> {
    match method {
        "tools/call" | "prompts/get" => Some("name"),
        "resources/read" => Some("uri"),
        _ => None,
    }
}

/// Check a modern request's envelope. Order: mirrored headers present and unambiguous, body
/// metadata well formed, headers equal to the body, then the revision is one served here.
pub(crate) fn check_modern(headers: &HeaderMap, method: &str, params: &Value) -> Result<(), Refusal> {
    let version_header = single(headers, HEADER_PROTOCOL)?
        .ok_or_else(|| Refusal::mismatch("Header mismatch: MCP-Protocol-Version is required."))?;
    let method_header = single(headers, HEADER_METHOD)?
        .ok_or_else(|| Refusal::mismatch("Header mismatch: Mcp-Method is required."))?;
    let field = name_field(method);
    let name_header = match (field, single(headers, HEADER_NAME)?) {
        (Some(_), None) => {
            return Err(Refusal::mismatch("Header mismatch: Mcp-Name is required."));
        }
        (None, Some(_)) => {
            return Err(Refusal::mismatch(
                "Header mismatch: Mcp-Name has no matching body field.",
            ));
        }
        (_, name) => name,
    };

    let meta = params
        .get("_meta")
        .and_then(Value::as_object)
        .ok_or_else(|| Refusal::invalid("params._meta is required."))?;
    let version = meta
        .get(META_VERSION)
        .and_then(Value::as_str)
        .ok_or_else(|| Refusal::invalid("params._meta protocolVersion is required."))?;
    if !meta.get(META_CAPABILITIES).is_some_and(Value::is_object) {
        return Err(Refusal::invalid(
            "params._meta clientCapabilities must be an object.",
        ));
    }

    if version_header != version {
        return Err(Refusal::mismatch(
            "Header mismatch: MCP-Protocol-Version does not match the body.",
        ));
    }
    if method_header != method {
        return Err(Refusal::mismatch(
            "Header mismatch: Mcp-Method does not match the body.",
        ));
    }
    if let (Some(field), Some(raw)) = (field, name_header) {
        let body = params
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| Refusal::mismatch("Header mismatch: Mcp-Name has no matching body value."))?;
        if decode_name(raw)? != body {
            return Err(Refusal::mismatch(
                "Header mismatch: Mcp-Name does not match the body.",
            ));
        }
    }

    // `2025-03-26` is served only through the `initialize` handshake, never per request.
    if version != MODERN_VERSION {
        return Err(Refusal::unsupported(version));
    }
    Ok(())
}

/// A legacy request after `initialize` may name only `2025-03-26` in `MCP-Protocol-Version`, or
/// omit it. A later
/// handshake revision is one this endpoint does not serve, so the request answers `400`
/// (2025-11-25 transports, Protocol Version Header).
pub(crate) fn check_legacy(headers: &HeaderMap) -> Result<(), Refusal> {
    match headers
        .get_all(HEADER_PROTOCOL)
        .iter()
        .find(|v| v.as_bytes() != LEGACY_VERSION.as_bytes())
    {
        Some(other) => Err(Refusal::unsupported(other.to_str().unwrap_or(""))),
        None => Ok(()),
    }
}

pub(crate) fn server_info() -> Value {
    json!({ "name": "kurokeep", "version": env!("CARGO_PKG_VERSION") })
}

/// Legacy `initialize` result: advertises only `2025-03-26`.
pub(crate) fn legacy_initialize() -> Value {
    json!({
        "protocolVersion": LEGACY_VERSION,
        "capabilities": {
            "tools": { "listChanged": false },
            "prompts": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false },
        },
        "serverInfo": server_info(),
    })
}

/// Modern `server/discover` result. Identity and cache hints are added by [`ok`].
pub(crate) fn discover() -> Value {
    json!({
        "supportedVersions": SUPPORTED,
        "capabilities": { "tools": {}, "prompts": {}, "resources": {} },
    })
}

/// Results that carry caching hints. Every answer depends on the caller's grants.
fn cacheable(method: &str) -> bool {
    matches!(
        method,
        "server/discover" | "tools/list" | "prompts/list" | "resources/list" | "resources/read"
    )
}

pub(crate) fn ok(era: Era, id: Value, method: &str, mut result: Value) -> Response {
    let version = match era {
        Era::Legacy => LEGACY_VERSION,
        Era::Modern => {
            if let Some(obj) = result.as_object_mut() {
                obj.insert("resultType".into(), json!("complete"));
                if cacheable(method) {
                    obj.insert("ttlMs".into(), json!(0));
                    obj.insert("cacheScope".into(), json!("private"));
                }
                let meta = obj.entry("_meta").or_insert_with(|| Value::Object(Map::new()));
                if let Some(meta) = meta.as_object_mut() {
                    meta.insert(META_SERVER.into(), server_info());
                }
            }
            MODERN_VERSION
        }
    };
    (
        StatusCode::OK,
        [(HEADER_PROTOCOL, version)],
        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
    )
        .into_response()
}

/// A JSON-RPC error body. Legacy writes `id: null` when the id is unknown, as before. The
/// `2026-07-28` error schema allows a string or integer id or none, never `null`, so modern
/// omits it.
fn error_body(era: Era, id: Option<Value>, error: Value) -> Value {
    match (era, id) {
        (Era::Legacy, id) => json!({ "jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "error": error }),
        (Era::Modern, Some(id)) if super::valid_id(&id) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": error })
        }
        (Era::Modern, _) => json!({ "jsonrpc": "2.0", "error": error }),
    }
}

/// A JSON-RPC error. Legacy answers keep HTTP 200 and their codes. A modern unknown method
/// answers 404 and a modern invalid request or unreadable body 400. `2026-07-28` forbids emitting `-32002` (replaced by `-32602`), so a modern
/// refusal of an ungranted or unknown target uses `-32602` with the same message.
pub(crate) fn err(era: Era, id: Option<Value>, err: RpcErr) -> Response {
    let (status, version, code) = match era {
        Era::Legacy => (StatusCode::OK, LEGACY_VERSION, err.code),
        Era::Modern if err.code == -32601 => (StatusCode::NOT_FOUND, MODERN_VERSION, err.code),
        Era::Modern if matches!(err.code, -32600 | -32700) => {
            (StatusCode::BAD_REQUEST, MODERN_VERSION, err.code)
        }
        Era::Modern if err.code == -32002 => (StatusCode::OK, MODERN_VERSION, -32602),
        Era::Modern => (StatusCode::OK, MODERN_VERSION, err.code),
    };
    (
        status,
        [(HEADER_PROTOCOL, version)],
        Json(error_body(
            era,
            id,
            json!({ "code": code, "message": err.message }),
        )),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::{body::to_bytes, http::StatusCode};
    use kernel::{ApiError, Code};
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::{Era, HEADER_PROTOCOL, LEGACY_VERSION, MODERN_VERSION, decode_name, encode_name, err};
    use crate::{anthropic_gateway::anthropic_error, mcp::api_to_rpc, openai_gateway::openai_error};

    /// The spec's examples (2026-07-28 Streamable HTTP, Value Encoding), and the round trip.
    #[test]
    fn mcp_name_encoding_matches_the_spec() {
        for (name, sent) in [
            ("get_weather", "get_weather"),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
        ] {
            assert_eq!(encode_name(name), sent, "{name}");
            assert_eq!(decode_name(sent).ok().as_deref(), Some(name), "{name}");
        }
    }

    #[tokio::test]
    async fn gateway_handlers_format_every_code_without_leaks_or_modern_mcp_violations() {
        const SECRET_CAUSE: &str = "PRIVATE_SQL_CAUSE_99182";
        const SECRET_FIX: &str = "PRIVATE_FIX_SENTINEL_77314";
        let req_id = Uuid::nil();
        let req_id_str = req_id.to_string();

        let make_err = |code: Code| {
            let base = if code == Code::Internal {
                ApiError::internal(SECRET_CAUSE)
            } else {
                ApiError::new(code)
            };
            base.request(req_id).fix(SECRET_FIX)
        };

        for &code in Code::ALL {
            // OpenAI handler path.
            let resp = openai_error(make_err(code));
            assert!(resp.status().is_client_error() || resp.status().is_server_error());
            let raw = to_bytes(resp.into_body(), 16 * 1024).await.expect("openai bytes");
            let text = String::from_utf8(raw.to_vec()).expect("utf8");
            assert!(
                !text.contains(SECRET_CAUSE) && !text.contains(SECRET_FIX) && !text.contains(&req_id_str)
            );
            let body: Value = serde_json::from_str(&text).expect("openai json");
            assert!(body["error"]["type"].is_string() && body["error"]["message"].is_string());

            // Anthropic handler path.
            let resp = anthropic_error(make_err(code));
            assert!(resp.status().is_client_error() || resp.status().is_server_error());
            let raw = to_bytes(resp.into_body(), 16 * 1024)
                .await
                .expect("anthropic bytes");
            let text = String::from_utf8(raw.to_vec()).expect("utf8");
            assert!(
                !text.contains(SECRET_CAUSE) && !text.contains(SECRET_FIX) && !text.contains(&req_id_str)
            );
            let body: Value = serde_json::from_str(&text).expect("anthropic json");
            assert_eq!(body["type"], "error");
            assert!(body["error"]["type"].is_string() && body["error"]["message"].is_string());

            // Legacy MCP keeps `id: null` when id is None or Null, and echoes valid ids.
            for (input_id, expected_id) in [
                (None, Value::Null),
                (Some(Value::Null), Value::Null),
                (Some(json!("req-1")), json!("req-1")),
            ] {
                let resp = err(Era::Legacy, input_id, api_to_rpc(make_err(code)));
                assert_eq!(resp.status(), StatusCode::OK);
                assert_eq!(resp.headers()[HEADER_PROTOCOL], LEGACY_VERSION);
                let raw = to_bytes(resp.into_body(), 16 * 1024).await.expect("legacy bytes");
                let text = String::from_utf8(raw.to_vec()).expect("utf8");
                assert!(
                    !text.contains(SECRET_CAUSE) && !text.contains(SECRET_FIX) && !text.contains(&req_id_str)
                );
                let body: Value = serde_json::from_str(&text).expect("legacy json");
                assert_eq!(body["jsonrpc"], "2.0");
                assert_eq!(body["id"], expected_id);
                assert!(body["error"]["code"].is_i64() && body["error"]["message"].is_string());
            }

            // Modern MCP drops None/Null/invalid ids, preserves valid string/int ids, and never emits -32002.
            for (input_id, expected_id) in [
                (None, None),
                (Some(Value::Null), None),
                (Some(json!(true)), None),
                (Some(json!("req-1")), Some(json!("req-1"))),
                (Some(json!(42)), Some(json!(42))),
            ] {
                let resp = err(Era::Modern, input_id, api_to_rpc(make_err(code)));
                assert_eq!(resp.headers()[HEADER_PROTOCOL], MODERN_VERSION);
                let raw = to_bytes(resp.into_body(), 16 * 1024).await.expect("modern bytes");
                let text = String::from_utf8(raw.to_vec()).expect("utf8");
                assert!(
                    !text.contains(SECRET_CAUSE) && !text.contains(SECRET_FIX) && !text.contains(&req_id_str)
                );
                let body: Value = serde_json::from_str(&text).expect("modern json");
                assert_eq!(body["jsonrpc"], "2.0");
                assert_eq!(body.get("id").cloned(), expected_id, "{code:?}");
                let rpc_code = body["error"]["code"].as_i64().expect("rpc code");
                assert_ne!(rpc_code, -32002, "modern MCP must remap -32002 for {code:?}");
            }
        }
    }
}
