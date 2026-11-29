//! W3C Trace Context propagation (`traceparent` and bounded `tracestate`) plus task-local
//! propagation across request execution.

use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, HeaderValue, request::Parts},
};
use uuid::Uuid;

use crate::error::ApiError;

const TRACEPARENT_LEN: usize = 55;
const MAX_TRACESTATE_BYTES: usize = 512;
const MAX_TRACESTATE_MEMBERS: usize = 32;
const MAX_TRACESTATE_ITEM_LEN: usize = 256;

tokio::task_local! {
    /// Current request trace context set by `context::resolve_origin`.
    pub static TRACE_CONTEXT: TraceContext;
}

/// Active W3C Trace Context for the current request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    pub sampled: bool,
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
            tracestate: None,
        }
    }

    /// Parse inbound W3C `traceparent` and `tracestate` headers, falling back to a fresh root
    /// context on missing, duplicate, or invalid `traceparent`.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let mut all = headers.get_all("traceparent").iter();
        let inbound = match (all.next(), all.next()) {
            (Some(first), None) => first.to_str().ok().and_then(parse_traceparent),
            _ => None,
        };
        let Some((trace_id, parent_id, sampled)) = inbound else {
            return Self::new_root();
        };
        Self {
            trace_id,
            span_id: new_span_id(),
            parent_span_id: Some(parent_id),
            sampled,
            tracestate: parse_tracestate(headers),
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use axum::http::HeaderValue;

    use super::*;

    const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const PARENT_ID: &str = "00f067aa0ba902b7";

    fn headers_with(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, HeaderValue::from_str(v).expect("header value"));
        }
        h
    }

    #[test]
    fn valid_v00_traceparent_preserves_trace_id_sets_parent_and_masks_flags() {
        let inbound = format!("00-{TRACE_ID}-{PARENT_ID}-ff");
        let ctx = TraceContext::from_headers(&headers_with(&[("traceparent", &inbound)]));
        assert_eq!(ctx.trace_id_hex(), TRACE_ID);
        assert_eq!(ctx.parent_span_id_hex().as_deref(), Some(PARENT_ID));
        assert_ne!(ctx.span_id_hex(), PARENT_ID);
        assert_ne!(ctx.span_id, [0u8; 8]);
        assert!(ctx.sampled);
        assert!(ctx.traceparent().ends_with("-01"));

        let unsampled = format!("00-{TRACE_ID}-{PARENT_ID}-02");
        let ctx2 = TraceContext::from_headers(&headers_with(&[("traceparent", &unsampled)]));
        assert_eq!(ctx2.trace_id_hex(), TRACE_ID);
        assert!(!ctx2.sampled);
        assert!(ctx2.traceparent().ends_with("-00"));

        let ows_padded = format!(" \t00-{TRACE_ID}-{PARENT_ID}-01\t ");
        let ctx3 = TraceContext::from_headers(&headers_with(&[("traceparent", &ows_padded)]));
        assert_eq!(ctx3.trace_id_hex(), TRACE_ID);
        assert_eq!(ctx3.parent_span_id_hex().as_deref(), Some(PARENT_ID));
        assert!(ctx3.sampled);
    }

    #[test]
    fn invalid_or_duplicate_traceparent_creates_fresh_unsampled_root() {
        let valid = format!("00-{TRACE_ID}-{PARENT_ID}-01");
        let too_long = format!("{valid}00");
        let upper = format!("00-{}-{PARENT_ID}-01", TRACE_ID.to_ascii_uppercase());
        let bad_ver = format!("01-{TRACE_ID}-{PARENT_ID}-01");
        let ff_ver = format!("ff-{TRACE_ID}-{PARENT_ID}-01");
        let zero_trace = format!("00-{}-{PARENT_ID}-01", "0".repeat(32));
        let zero_parent = format!("00-{TRACE_ID}-{}-01", "0".repeat(16));
        let bad_dash = format!("00_{TRACE_ID}-{PARENT_ID}-01");
        let internal_ws = format!("00-{TRACE_ID}- {}-01", &PARENT_ID[1..]);
        let non_ows_nl = format!("{valid}\n");
        let non_ows_vtab = format!("\x0b{valid}");

        for case in [
            too_long.as_str(),
            "00-short",
            upper.as_str(),
            bad_ver.as_str(),
            ff_ver.as_str(),
            zero_trace.as_str(),
            zero_parent.as_str(),
            bad_dash.as_str(),
            internal_ws.as_str(),
        ] {
            let h = headers_with(&[("traceparent", case), ("tracestate", "congo=1")]);
            let ctx = TraceContext::from_headers(&h);
            assert_ne!(ctx.trace_id_hex(), TRACE_ID, "{case}");
            assert_eq!(ctx.parent_span_id, None, "{case}");
            assert!(!ctx.sampled, "{case}");
            assert_eq!(ctx.tracestate, None, "{case}");
        }
        assert_eq!(parse_traceparent(&non_ows_nl), None);
        assert_eq!(parse_traceparent(&non_ows_vtab), None);

        // Duplicate traceparent headers are rejected per W3C section 3.2.4.
        let dup = headers_with(&[
            ("traceparent", &valid),
            ("traceparent", &valid),
            ("tracestate", "congo=1"),
        ]);
        let ctx = TraceContext::from_headers(&dup);
        assert_ne!(ctx.trace_id_hex(), TRACE_ID);
        assert_eq!(ctx.parent_span_id, None);
        assert!(!ctx.sampled);
        assert_eq!(ctx.tracestate, None);
    }

    #[test]
    fn tracestate_is_bounded_deduplicated_and_dropped_silently_when_invalid() {
        let valid_tp = format!("00-{TRACE_ID}-{PARENT_ID}-01");

        // Absent traceparent drops tracestate.
        let orphan = headers_with(&[("tracestate", "rojo=1")]);
        assert_eq!(TraceContext::from_headers(&orphan).tracestate, None);

        // Multiple headers joined, spaces and tabs trimmed at list boundaries, duplicate keys keep first.
        let multi = headers_with(&[
            ("traceparent", &valid_tp),
            ("tracestate", " congo=first\t ,\t1a@vendor-1=ok "),
            ("tracestate", "congo=second,\trojo=two\t"),
        ]);
        let ctx = TraceContext::from_headers(&multi);
        assert_eq!(ctx.trace_id_hex(), TRACE_ID);
        assert_eq!(
            ctx.tracestate.as_deref(),
            Some("congo=first,1a@vendor-1=ok,rojo=two")
        );

        // Exceeds 512 bytes -> dropped silently without invalidating traceparent.
        let big_val = "a".repeat(250);
        let big_state = format!("k1={big_val},k2={big_val},k3=1234567890");
        assert!(big_state.len() > 512);
        let over_bytes = headers_with(&[("traceparent", &valid_tp), ("tracestate", &big_state)]);
        let ctx = TraceContext::from_headers(&over_bytes);
        assert_eq!(ctx.trace_id_hex(), TRACE_ID);
        assert_eq!(ctx.tracestate, None);

        // Exceeds 32 members -> dropped silently.
        let too_many = (0..33).map(|i| format!("k{i}=1")).collect::<Vec<_>>().join(",");
        let over_members = headers_with(&[("traceparent", &valid_tp), ("tracestate", &too_many)]);
        let ctx = TraceContext::from_headers(&over_members);
        assert_eq!(ctx.trace_id_hex(), TRACE_ID);
        assert_eq!(ctx.tracestate, None);

        // Key > 256 or value > 256 -> dropped silently.
        let long_key = format!("{}=1", "a".repeat(257));
        let long_val = format!("a={}", "v".repeat(257));
        for bad in [
            long_key.as_str(),
            long_val.as_str(),
            "BadKey=1",
            "1bad=1",
            "a@1vendor=1",
            "a@b@c=1",
            "noequals",
            "a=val=extra",
            "a=",
            "a=val\twith_tab",
            "a=\tval",
            "bad\tkey=1",
        ] {
            let h = headers_with(&[("traceparent", &valid_tp), ("tracestate", bad)]);
            let ctx = TraceContext::from_headers(&h);
            assert_eq!(ctx.trace_id_hex(), TRACE_ID, "{bad}");
            assert_eq!(ctx.tracestate, None, "{bad}");
        }

        // Non-UTF-8 or control char raw header -> dropped silently.
        let mut non_utf8 = headers_with(&[("traceparent", &valid_tp)]);
        non_utf8.append(
            "tracestate",
            HeaderValue::from_bytes(b"a=\xff").expect("raw bytes"),
        );
        let ctx = TraceContext::from_headers(&non_utf8);
        assert_eq!(ctx.trace_id_hex(), TRACE_ID);
        assert_eq!(ctx.tracestate, None);
    }

    #[test]
    fn generated_ids_are_nonzero_and_distinct() {
        let mut traces = HashSet::new();
        let mut spans = HashSet::new();
        for _ in 0..64 {
            let tid = new_trace_id();
            let sid = new_span_id();
            assert_ne!(tid, [0u8; 16]);
            assert_ne!(sid, [0u8; 8]);
            assert!(traces.insert(tid));
            assert!(spans.insert(sid));
        }
    }

    #[tokio::test]
    async fn task_local_and_extractor_expose_active_trace_context() {
        assert_eq!(current_trace_context(), None);
        assert_eq!(current_trace_id_hex(), None);
        assert_eq!(current_span_id_hex(), None);

        let ctx = TraceContext::new_root();
        let expected_tid = ctx.trace_id_hex();
        let expected_sid = ctx.span_id_hex();
        TRACE_CONTEXT
            .scope(ctx.clone(), async {
                assert_eq!(current_trace_context().as_ref(), Some(&ctx));
                assert_eq!(current_trace_id_hex().as_deref(), Some(expected_tid.as_str()));
                assert_eq!(current_span_id_hex().as_deref(), Some(expected_sid.as_str()));
            })
            .await;

        let req = axum::http::Request::builder().body(()).expect("req");
        let (mut parts, ()) = req.into_parts();
        assert!(TraceContext::from_request_parts(&mut parts, &()).await.is_err());
        parts.extensions.insert(ctx.clone());
        let extracted = TraceContext::from_request_parts(&mut parts, &())
            .await
            .expect("extracted trace context");
        assert_eq!(extracted, ctx);
    }
}
