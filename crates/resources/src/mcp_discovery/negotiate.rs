//! Which protocol era an upstream speaks, read from its answer to one `server/discover` sent at
//! MCP `2026-07-28` (modern). The answer is classified before any fallback, and only these lead
//! to the legacy `initialize` handshake: HTTP 400 whose body is not a recognized modern error;
//! HTTP 404 whose body is empty, not a JSON-RPC answer at all, or a well-formed `-32601` error to
//! this request; and HTTP 200 with a `-32601` or `-32602` error to this request. Those are what
//! servers without `server/discover` answer: Kurokeep's own `/mcp` gives 200 and `-32601`, the Python SDK's
//! stateless JSON mode 200 and `-32602`, and many others 404. A refused credential, a rate
//! limit, a server error, a redirect, a transport failure or a malformed success stops the
//! exchange instead: none of them says the upstream is legacy.

use serde_json::{Value, json};

use super::{
    Failure,
    answer::{self, Reply},
};
use crate::mcp::repeated_keys::repeats_along;

/// The modern revision offered. Only this one is spoken in modern mode.
pub(super) const MODERN: &str = "2026-07-28";
pub(super) const HEADER_METHOD: &str = "mcp-method";

const HEADER_MISMATCH: i64 = -32020;
const MISSING_CAPABILITY: i64 = -32021;
const UNSUPPORTED_VERSION: i64 = -32022;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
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
    matches!(status, 200 | 400 | 404)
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
            Reply::Error {
                code: METHOD_NOT_FOUND | INVALID_PARAMS,
                own: true,
                ..
            } => Ok(Era::Legacy(legacy[0])),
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
        404 => match answer::reply(media, bytes, id) {
            Ok(Reply::Error {
                code: METHOD_NOT_FOUND,
                own: true,
                ..
            }) => Ok(Era::Legacy(legacy[0])),
            Ok(_) => Err(Failure::Http),
            // A JSON-RPC answer, even one to another request or with a broken error, is not
            // what a missing route sends.
            Err(_) if answer::is_response(media, bytes) => Err(Failure::Malformed),
            Err(_) => Ok(Era::Legacy(legacy[0])),
        },
        _ => Err(Failure::Http),
    }
}

/// What a modern `tools/call` was answered.
#[derive(Debug)]
pub(super) enum Called {
    /// A complete result. The tool may have run.
    Result(Value),
    /// The upstream refused the request for its version, so nothing ran: send `initialize`
    /// offering this legacy revision, then the call once more.
    Legacy(&'static str),
}

/// Classify the answer to the modern `tools/call` request `id`. Unlike [`classify`], this
/// treats any doubt as "the tool may have run". Only one answer leads to the legacy path: the
/// spec's version refusal, a `400` with an `application/json` body holding a `-32022` error
/// that carries this request's id, names [`MODERN`] in `data.requested`, and lists a revision
/// of `legacy` among the first 32 entries (`MAX_SUPPORTED`) of `data.supported`, read the same by
/// any parser ([`unambiguous`]). Every other answer is a failure and is never sent again: a
/// `200` error, `-32601` and `-32602` included, since it may come from a tool that ran; a
/// refusal sent as an event stream, which may hold a result beside it; a `400` that holds a
/// result or another error; a `-32022` that is not ours or names another version; and any `404`.
/// A complete `200` result is accepted as JSON or as an event stream.
pub(super) fn called(
    status: u16,
    media: Option<&str>,
    bytes: &[u8],
    id: u64,
    legacy: &[&'static str],
) -> Result<Called, Failure> {
    let reply = answer::reply(media, bytes, id);
    match (status, reply) {
        (200, reply) => match reply? {
            Reply::Result(result) => {
                complete(&result, false)?;
                Ok(Called::Result(result))
            }
            Reply::Error {
                code: HEADER_MISMATCH | MISSING_CAPABILITY,
                ..
            } => Err(Failure::Negotiation),
            Reply::Error { .. } => Err(Failure::RpcError),
        },
        (
            400,
            Ok(Reply::Error {
                code: UNSUPPORTED_VERSION,
                data,
                own: true,
            }),
        ) if data["requested"] == MODERN && unambiguous(media, bytes, &data) => {
            match modern_error(UNSUPPORTED_VERSION, &data, legacy) {
                Some(Ok(Era::Legacy(offer))) => Ok(Called::Legacy(offer)),
                _ => Err(Failure::Revision),
            }
        }
        (
            400,
            Ok(Reply::Error {
                code: HEADER_MISMATCH | MISSING_CAPABILITY,
                ..
            }),
        ) => Err(Failure::Negotiation),
        _ => Err(Failure::Http),
    }
}

/// Whether a version refusal is beyond doubt: one plain JSON object (never an event stream,
/// which may hold a result beside it), with no key repeated in the envelope, `error` or
/// `error.data`, and `data.supported` an array of strings only. A body that a parser keeping
/// the first copy of a key would read otherwise may hide a result, so it is never resent.
fn unambiguous(media: Option<&str>, bytes: &[u8], data: &Value) -> bool {
    let strings = data["supported"]
        .as_array()
        .is_some_and(|l| l.iter().all(Value::is_string));
    let json = media == Some("application/json");
    let raw = std::str::from_utf8(bytes);
    strings && json && raw.is_ok_and(|raw| !repeats_along(raw, &["error", "data"]))
}

/// A `DiscoverResult`: complete, offering [`MODERN`], with tools.
fn discovered(result: &Value) -> Result<Era, Failure> {
    complete(result, false)?;
    let offers = result["supportedVersions"]
        .as_array()
        .is_some_and(|v| v.iter().any(|r| r == MODERN));
    if !offers || !result["capabilities"]["tools"].is_object() {
        return Err(Failure::Revision);
    }
    Ok(Era::Modern)
}

/// A result's `resultType`: exactly `complete`, or, from a `legacy` upstream only, absent. An
/// interim `input_required`, `null`, or any other value is not read as content, so a list not
/// marked complete never counts as the upstream's whole list.
pub(super) fn complete(result: &Value, legacy: bool) -> Result<(), Failure> {
    match result.get("resultType") {
        None if legacy => Ok(()),
        Some(Value::String(t)) if t == "complete" => Ok(()),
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
