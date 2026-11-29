use std::collections::HashSet;

use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, HeaderValue},
};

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
fn valid_v00_traceparent_preserves_trace_id_sets_parent_and_builds_child() {
    let inbound = format!("00-{TRACE_ID}-{PARENT_ID}-ff");
    let h = headers_with(&[
        ("traceparent", &inbound),
        ("tracestate", "rojo=00f067aa0ba902b7,congo=t61rcWkgMzE"),
    ]);
    let blocked = TraceContext::from_headers(&h, 0.0, false);
    assert!(blocked.inherited);
    assert!(!blocked.sampled, "sample_ratio=0.0 blocks untrusted parent flag");

    let ctx = TraceContext::from_headers(&h, 0.0, true);
    assert!(ctx.inherited);
    assert_eq!(ctx.trace_id_hex(), TRACE_ID);
    assert_eq!(ctx.parent_span_id_hex().as_deref(), Some(PARENT_ID));
    assert_ne!(ctx.span_id_hex(), PARENT_ID);
    assert_ne!(ctx.span_id, [0u8; 8]);
    assert!(ctx.sampled);
    assert!(ctx.traceparent().ends_with("-01"));
    assert_eq!(
        ctx.tracestate.as_deref(),
        Some("rojo=00f067aa0ba902b7,congo=t61rcWkgMzE")
    );

    let child = ctx.child();
    assert_eq!(child.trace_id, ctx.trace_id);
    assert_eq!(child.parent_span_id, Some(ctx.span_id));
    assert_ne!(child.span_id, ctx.span_id);
    assert!(child.inherited);
    assert!(child.traceparent().starts_with(&format!("00-{TRACE_ID}-")));
    assert!(child.traceparent().ends_with("-01"));

    let unsampled = format!("00-{TRACE_ID}-{PARENT_ID}-02");
    let ctx2 = TraceContext::from_headers(&headers_with(&[("traceparent", &unsampled)]), 1.0, false);
    assert_eq!(ctx2.trace_id_hex(), TRACE_ID);
    assert!(!ctx2.sampled, "flags=02 with sampled bit unset stays unsampled");
    assert!(ctx2.traceparent().ends_with("-00"));

    let ows_padded = format!(" \t00-{TRACE_ID}-{PARENT_ID}-01\t ");
    let ctx3 = TraceContext::from_headers(&headers_with(&[("traceparent", &ows_padded)]), 0.0, true);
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
        "not-a-traceparent",
        upper.as_str(),
        bad_ver.as_str(),
        ff_ver.as_str(),
        zero_trace.as_str(),
        zero_parent.as_str(),
        bad_dash.as_str(),
        internal_ws.as_str(),
    ] {
        let h = headers_with(&[("traceparent", case), ("tracestate", "congo=1")]);
        let ctx = TraceContext::from_headers(&h, 0.0, true);
        assert!(!ctx.inherited, "{case}");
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
    let ctx = TraceContext::from_headers(&dup, 0.0, true);
    assert!(!ctx.inherited);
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
    assert_eq!(TraceContext::from_headers(&orphan, 0.0, true).tracestate, None);

    // Multiple headers joined, spaces and tabs trimmed at list boundaries, duplicate keys keep first.
    let multi = headers_with(&[
        ("traceparent", &valid_tp),
        ("tracestate", " congo=first\t ,\t1a@vendor-1=ok "),
        ("tracestate", "congo=second,\trojo=two\t"),
    ]);
    let ctx = TraceContext::from_headers(&multi, 0.0, true);
    assert_eq!(ctx.trace_id_hex(), TRACE_ID);
    assert_eq!(
        ctx.tracestate.as_deref(),
        Some("congo=first,1a@vendor-1=ok,rojo=two")
    );

    // Exceeds 512 bytes -> dropped silently without invalidating traceparent.
    let big_val = "a".repeat(250);
    let big_state = format!("k1={big_val},k2={big_val},k3=1234567890");
    assert!(big_state.len() > MAX_TRACESTATE_BYTES);
    let over_bytes = headers_with(&[("traceparent", &valid_tp), ("tracestate", &big_state)]);
    let ctx = TraceContext::from_headers(&over_bytes, 1.0, false);
    assert_eq!(ctx.trace_id_hex(), TRACE_ID);
    assert_eq!(ctx.tracestate, None);

    // Exceeds 32 members -> dropped silently.
    let too_many = (0..33).map(|i| format!("k{i}=1")).collect::<Vec<_>>().join(",");
    let over_members = headers_with(&[("traceparent", &valid_tp), ("tracestate", &too_many)]);
    let ctx = TraceContext::from_headers(&over_members, 1.0, false);
    assert_eq!(ctx.trace_id_hex(), TRACE_ID);
    assert_eq!(ctx.tracestate, None);

    // Key > 256, value > 256, or invalid syntax -> dropped silently.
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
        let ctx = TraceContext::from_headers(&h, 1.0, false);
        assert_eq!(ctx.trace_id_hex(), TRACE_ID, "{bad}");
        assert_eq!(ctx.tracestate, None, "{bad}");
    }

    // Non-UTF-8 or control char raw header -> dropped silently.
    let mut non_utf8 = headers_with(&[("traceparent", &valid_tp)]);
    non_utf8.append(
        "tracestate",
        HeaderValue::from_bytes(b"a=\xff").expect("raw bytes"),
    );
    let ctx = TraceContext::from_headers(&non_utf8, 1.0, false);
    assert_eq!(ctx.trace_id_hex(), TRACE_ID);
    assert_eq!(ctx.tracestate, None);
}

#[test]
fn generated_ids_are_nonzero_and_head_sampling_is_uniform_across_uuidv4() {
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

    let empty = HeaderMap::new();
    assert!(!TraceContext::from_headers(&empty, 0.0, false).sampled);
    assert!(TraceContext::from_headers(&empty, 1.0, false).sampled);

    let mut hits_10 = 0usize;
    let mut hits_75 = 0usize;
    for _ in 0..2000 {
        let tid = new_trace_id();
        hits_10 += usize::from(should_sample(&tid, 0.10));
        hits_75 += usize::from(should_sample(&tid, 0.75));
    }
    assert!(
        (100..=320).contains(&hits_10),
        "0.10 sampling on 2000 UUIDv4 trace IDs produced {hits_10}"
    );
    assert!(
        (1350..=1650).contains(&hits_75),
        "0.75 sampling on 2000 UUIDv4 trace IDs produced {hits_75}"
    );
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
