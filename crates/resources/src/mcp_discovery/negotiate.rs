//! Which protocol era an upstream speaks, read from its answer to one `server/discover` sent at
//! MCP `2026-07-28` (modern). The answer is classified before any fallback, and only two answers
//! lead to the legacy `initialize` handshake: HTTP 400 whose body is not a recognized modern
//! error, and HTTP 200 with a `-32601` error to this request, which is what a server without
//! `server/discover` (Kurokeep's own `/mcp` among them) answers. A refused credential, a rate
//! limit, a server error, a redirect, a transport failure or a malformed success stops the
//! exchange instead: none of them says the upstream is legacy.

use serde_json::{Value, json};

use super::{
    Failure,
    answer::{self, Reply},
};

/// The modern revision offered. Only this one is spoken in modern mode.
pub(super) const MODERN: &str = "2026-07-28";
pub(super) const HEADER_METHOD: &str = "mcp-method";

const HEADER_MISMATCH: i64 = -32020;
const MISSING_CAPABILITY: i64 = -32021;
const UNSUPPORTED_VERSION: i64 = -32022;
const METHOD_NOT_FOUND: i64 = -32601;
/// Versions read from an `UnsupportedProtocolVersion` error.
const MAX_SUPPORTED: usize = 32;

/// How the exchange goes on after the probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Era {
    /// The upstream answered `server/discover` at [`MODERN`] and has tools.
    Modern,
    /// Send `initialize`, offering this legacy revision.
    Legacy(&'static str),
}

/// The per-request `_meta` of a modern request. The client offers no capabilities.
pub(super) fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientInfo": { "name": "kurokeep", "version": env!("CARGO_PKG_VERSION") },
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// Whether the probe's status is one whose body is read at all.
pub(super) fn readable(status: u16) -> bool {
    matches!(status, 200 | 400)
}

/// Classify the answer to the `server/discover` request `id`. `legacy` lists the legacy
/// revisions this client accepts, most preferred first; `legacy[0]` is the one it offers.
pub(super) fn classify(
    status: u16,
    media: Option<&str>,
    bytes: &[u8],
    id: u64,
    legacy: &[&'static str],
) -> Result<Era, Failure> {
    match status {
        200 => match answer::reply(media, bytes, id)? {
            Reply::Result(result) => discovered(&result),
            Reply::Error { code, own: true, .. } if code == METHOD_NOT_FOUND => Ok(Era::Legacy(legacy[0])),
            Reply::Error { code, data, .. } => {
                modern_error(code, &data, legacy).unwrap_or(Err(Failure::RpcError))
            }
        },
        400 => match answer::reply(media, bytes, id) {
            Ok(Reply::Error { code, data, .. }) => {
                modern_error(code, &data, legacy).unwrap_or(Ok(Era::Legacy(legacy[0])))
            }
            _ => Ok(Era::Legacy(legacy[0])),
        },
        _ => Err(Failure::Http),
    }
}

/// A `DiscoverResult`: complete, offering [`MODERN`], with tools.
fn discovered(result: &Value) -> Result<Era, Failure> {
    complete(result)?;
    let offers = result["supportedVersions"]
        .as_array()
        .is_some_and(|v| v.iter().any(|r| r == MODERN));
    if !offers || !result["capabilities"]["tools"].is_object() {
        return Err(Failure::Revision);
    }
    Ok(Era::Modern)
}

/// A result's `resultType`: absent (an earlier revision) or `complete`. An interim
/// `input_required`, or any other value, is not read as content.
pub(super) fn complete(result: &Value) -> Result<(), Failure> {
    match &result["resultType"] {
        Value::Null => Ok(()),
        Value::String(t) if t == "complete" => Ok(()),
        _ => Err(Failure::Incomplete),
    }
}

/// The meaning of a recognized modern error, or `None` for any other code. An unsupported
/// version leads to the most preferred legacy revision the upstream also lists, if any; a header
/// or capability error means the upstream is modern and refused this request.
fn modern_error(code: i64, data: &Value, legacy: &[&'static str]) -> Option<Result<Era, Failure>> {
    match code {
        UNSUPPORTED_VERSION => {
            let listed = data["supported"].as_array().map_or(&[][..], Vec::as_slice);
            let listed = &listed[..listed.len().min(MAX_SUPPORTED)];
            let pick = legacy.iter().find(|r| listed.iter().any(|l| l == **r));
            Some(pick.map(|r| Era::Legacy(r)).ok_or(Failure::Revision))
        }
        HEADER_MISMATCH | MISSING_CAPABILITY => Some(Err(Failure::Negotiation)),
        _ => None,
    }
}
