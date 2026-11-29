//! W3C Trace Context propagation (`traceparent` and bounded `tracestate`), head sampling,
//! and task-local/request-part extraction across request execution.

use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, HeaderValue, request::Parts},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::ApiError;

#[cfg(test)]
#[path = "trace_context_tests.rs"]
mod tests;

const TRACEPARENT_LEN: usize = 55;
const MAX_TRACESTATE_BYTES: usize = 512;
const MAX_TRACESTATE_MEMBERS: usize = 32;
const MAX_TRACESTATE_ITEM_LEN: usize = 256;

tokio::task_local! {
    /// Current request trace context set by `context::resolve_origin`.
    pub static TRACE_CONTEXT: TraceContext;
}

/// Sanitized outbound W3C trace headers propagated to upstream model providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundTrace {
    pub traceparent: String,
    pub tracestate: Option<String>,
}

/// Per-request W3C Trace Context propagated across HTTP boundaries, model calls, SQL, search, and MCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    pub sampled: bool,
    /// `true` only when parsed from a valid single inbound `traceparent` request header.
    pub inherited: bool,
    /// Sanitized `tracestate` preserved only when `inherited` is `true`.
    pub tracestate: Option<String>,
}

/// Generate a non-zero 8-byte span id from unmasked `Uuid::new_v4()` CSPRNG bytes.
pub fn new_span_id() -> [u8; 8] {
    loop {
        let b = *Uuid::new_v4().as_bytes();
        // Bytes 6 (version) and 8 (variant) carry fixed RFC 4122 bits; select 8 unmasked bytes.
        let id = [b[0], b[1], b[2], b[3], b[4], b[5], b[7], b[9]];
        if id != [0u8; 8] {
            return id;
        }
    }
}

/// Generate a non-zero 16-byte trace id from unmasked `Uuid::new_v4()` CSPRNG bytes.
pub fn new_trace_id() -> [u8; 16] {
    loop {
        let a = *Uuid::new_v4().as_bytes();
        let b = *Uuid::new_v4().as_bytes();
        // Combine 14 unmasked bytes from `a` and 2 unmasked bytes from `b`.
        let id = [
            a[0], a[1], a[2], a[3], a[4], a[5], a[7], a[9], a[10], a[11], a[12], a[13], a[14], a[15], b[0],
            b[1],
        ];
        if id != [0u8; 16] {
            return id;
        }
    }
}

/// Read the active request's `TraceContext` from the task-local scope, if set.
pub fn current_trace_context() -> Option<TraceContext> {
    TRACE_CONTEXT.try_with(Clone::clone).ok()
}

/// Read the active request's 32-character lowercase hex `trace_id`, if set.
pub fn current_trace_id_hex() -> Option<String> {
    TRACE_CONTEXT.try_with(TraceContext::trace_id_hex).ok()
}

/// Read the active request's 16-character lowercase hex `span_id`, if set.
pub fn current_span_id_hex() -> Option<String> {
    TRACE_CONTEXT.try_with(TraceContext::span_id_hex).ok()
}

impl TraceContext {
    /// Start a fresh root trace context with sampling disabled.
    pub fn new_root() -> Self {
        Self {
            trace_id: new_trace_id(),
            span_id: new_span_id(),
            parent_span_id: None,
            sampled: false,
            inherited: false,
            tracestate: None,
        }
    }

    /// Extract W3C `traceparent`/`tracestate` from HTTP request headers, or start a fresh root trace
    /// using deterministic head sampling. Multiple `traceparent` headers are rejected per W3C
    /// section 3.2.4. At untrusted ingress (`respect_parent_sampling = false`), inbound `sampled`
    /// flags cannot force tracing above `sample_ratio`.
    pub fn from_headers(headers: &HeaderMap, sample_ratio: f64, respect_parent_sampling: bool) -> Self {
        let mut all = headers.get_all("traceparent").iter();
        let inbound = match (all.next(), all.next()) {
            (Some(first), None) => first.to_str().ok().and_then(parse_traceparent),
            _ => None,
        };
        if let Some((trace_id, parent_span_id, parent_sampled)) = inbound {
            let tracestate = parse_tracestate(headers);
            let sampled = if respect_parent_sampling {
                parent_sampled
            } else {
                parent_sampled && should_sample(&trace_id, sample_ratio)
            };
            return Self {
                trace_id,
                span_id: new_span_id(),
                parent_span_id: Some(parent_span_id),
                sampled,
                inherited: true,
                tracestate,
            };
        }
        let trace_id = new_trace_id();
        Self {
            trace_id,
            span_id: new_span_id(),
            parent_span_id: None,
            sampled: should_sample(&trace_id, sample_ratio),
            inherited: false,
            tracestate: None,
        }
    }

    /// Unsampled synthetic context for unit tests that build `RequestCtx` directly.
    pub fn synthetic() -> Self {
        Self::new_root()
    }

    /// Derive a child span context preserving `trace_id`, `sampled`, `inherited`, and `tracestate`.
    pub fn child(&self) -> Self {
        Self {
            trace_id: self.trace_id,
            span_id: new_span_id(),
            parent_span_id: Some(self.span_id),
            sampled: self.sampled,
            inherited: self.inherited,
            tracestate: self.tracestate.clone(),
        }
    }

    pub fn trace_id_hex(&self) -> String {
        hex::encode(self.trace_id)
    }

    pub fn span_id_hex(&self) -> String {
        hex::encode(self.span_id)
    }

    pub fn parent_span_id_hex(&self) -> Option<String> {
        self.parent_span_id.map(hex::encode)
    }

    /// Format outbound W3C v00 `traceparent`, clearing all non-sampled trace flag bits.
    pub fn traceparent(&self) -> String {
        let flags = if self.sampled { "01" } else { "00" };
        format!("00-{}-{}-{flags}", self.trace_id_hex(), self.span_id_hex())
    }

    /// Encode outbound `traceparent` as an HTTP header value.
    pub fn header_value(&self) -> Option<HeaderValue> {
        HeaderValue::from_str(&self.traceparent()).ok()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for TraceContext {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<TraceContext>()
            .cloned()
            .ok_or_else(|| ApiError::internal("missing trace context"))
    }
}

fn is_lower_hex(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_traceparent(raw: &str) -> Option<([u8; 16], [u8; 8], bool)> {
    let raw = raw.trim_matches([' ', '\t']);
    let b = raw.as_bytes();
    if b.len() != TRACEPARENT_LEN || b[2] != b'-' || b[35] != b'-' || b[52] != b'-' {
        return None;
    }
    if &b[0..2] != b"00" {
        return None;
    }
    if !is_lower_hex(&b[3..35]) || !is_lower_hex(&b[36..52]) || !is_lower_hex(&b[53..55]) {
        return None;
    }
    let mut trace_id = [0u8; 16];
    hex::decode_to_slice(&b[3..35], &mut trace_id).ok()?;
    if trace_id == [0u8; 16] {
        return None;
    }
    let mut parent_id = [0u8; 8];
    hex::decode_to_slice(&b[36..52], &mut parent_id).ok()?;
    if parent_id == [0u8; 8] {
        return None;
    }
    let mut flags = [0u8; 1];
    hex::decode_to_slice(&b[53..55], &mut flags).ok()?;
    Some((trace_id, parent_id, (flags[0] & 0x01) != 0))
}

fn is_tracestate_key_tail(b: u8) -> bool {
    matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'*' | b'/')
}

fn is_valid_tracestate_key(key: &str) -> bool {
    if key.is_empty() || key.len() > MAX_TRACESTATE_ITEM_LEN {
        return false;
    }
    if let Some((tenant, system)) = key.split_once('@') {
        let tb = tenant.as_bytes();
        let sb = system.as_bytes();
        !(tb.is_empty() || tb.len() > 241 || sb.is_empty() || sb.len() > 14)
            && matches!(tb[0], b'a'..=b'z' | b'0'..=b'9')
            && tb[1..].iter().copied().all(is_tracestate_key_tail)
            && sb[0].is_ascii_lowercase()
            && sb[1..].iter().copied().all(is_tracestate_key_tail)
    } else {
        let b = key.as_bytes();
        b[0].is_ascii_lowercase() && b[1..].iter().copied().all(is_tracestate_key_tail)
    }
}

fn is_valid_tracestate_value(value: &str) -> bool {
    let b = value.as_bytes();
    if b.is_empty() || b.len() > MAX_TRACESTATE_ITEM_LEN {
        return false;
    }
    let last = b[b.len() - 1];
    if !matches!(last, 0x21..=0x7e) || last == b',' || last == b'=' {
        return false;
    }
    b[..b.len() - 1]
        .iter()
        .all(|&c| matches!(c, 0x20..=0x7e) && c != b',' && c != b'=')
}

fn parse_tracestate(headers: &HeaderMap) -> Option<String> {
    let mut joined = String::new();
    for (idx, val) in headers.get_all("tracestate").iter().enumerate() {
        let s = val.to_str().ok()?;
        if s.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
            return None;
        }
        let extra = usize::from(idx > 0) + s.len();
        if joined.len() + extra > MAX_TRACESTATE_BYTES {
            return None;
        }
        if idx > 0 {
            joined.push(',');
        }
        joined.push_str(s);
    }
    if joined.is_empty() {
        return None;
    }
    let mut seen_keys: Vec<&str> = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    let mut member_count = 0usize;
    for raw_member in joined.split(',') {
        let member = raw_member.trim_matches([' ', '\t']);
        if member.is_empty() {
            continue;
        }
        member_count += 1;
        if member_count > MAX_TRACESTATE_MEMBERS {
            return None;
        }
        let (key, value) = member.split_once('=')?;
        if !is_valid_tracestate_key(key) || !is_valid_tracestate_value(value) {
            return None;
        }
        if !seen_keys.contains(&key) {
            seen_keys.push(key);
            kept.push(member);
        }
    }
    if kept.is_empty() {
        return None;
    }
    let out = kept.join(",");
    (out.len() <= MAX_TRACESTATE_BYTES).then_some(out)
}

fn should_sample(trace_id: &[u8; 16], sample_ratio: f64) -> bool {
    if !sample_ratio.is_finite() || sample_ratio <= 0.0 {
        return false;
    }
    if sample_ratio >= 1.0 {
        return true;
    }
    let digest = Sha256::digest(trace_id);
    let v = u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    (v as f64) / 18_446_744_073_709_551_616.0_f64 < sample_ratio
}
