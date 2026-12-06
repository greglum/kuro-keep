//! `cache_control` from a `/v1/messages` body to the Anthropic wire body, without a database:
//! the parse seam, then what `gateway_dispatch::execute` does with system segments, then the
//! adapter.

use kernel::config::Limits;
use serde_json::{Value, json};

use super::{ParsedMessages, parse_body, request_hash};
use crate::{
    config::Pricing,
    model::{
        GenerateRequest, anthropic,
        cache::{forwards_breakpoints, join_system_segments},
    },
};

fn parse(body: Value) -> kernel::ApiResult<ParsedMessages> {
    let raw = serde_json::from_value(body).expect("body shape");
    parse_body(raw, None, &Limits::default())
}

/// The wire body for a target with `pricing`, mirroring `gateway_dispatch::execute` and
/// `GatewayDispatchInput::cache_for`.
fn wire_for(p: ParsedMessages, pricing: Option<&Pricing>) -> Value {
    let mut cache = p.cache;
    let mut system = p.system;
    if !p.system_segments.is_empty() {
        let (joined, marks) = join_system_segments(&p.system_segments, &p.system_separators, &p.system_cache);
        assert_eq!(
            system.as_deref(),
            Some(joined.as_str()),
            "marks never change the system text"
        );
        system = Some(joined);
        cache.system = marks;
    }
    if !forwards_breakpoints(pricing) {
        cache = Default::default();
    }
    let req = GenerateRequest {
        model: p.model,
        system,
        messages: p.messages,
        max_tokens: p.max_tokens,
        request_hash: String::new(),
        response_format: None,
        provider_options: None,
        tools: p.tools,
        tool_choice: p.tool_choice,
        parallel_tool_calls: p.parallel_tool_calls,
        trace: None,
        cache,
    };
    anthropic::body(&req).expect("body")
}

/// The wire body for a resource with a cache-write rate.
fn wire(p: ParsedMessages) -> Value {
    let pricing = Pricing {
        input_micros_per_mtok: 1,
        output_micros_per_mtok: 1,
        cache_read_micros_per_mtok: None,
        cache_write_micros_per_mtok: Some(1),
        reasoning_micros_per_mtok: None,
    };
    wire_for(p, Some(&pricing))
}

fn tool(name: &str) -> Value {
    json!({ "name": name, "input_schema": { "type": "object" } })
}

#[test]
fn breakpoints_reach_the_anthropic_wire_body_on_the_same_blocks() {
    let mut cached_tool = tool("search");
    cached_tool["cache_control"] = json!({ "type": "ephemeral" });
    let body = json!({
        "model": "claude-test", "max_tokens": 16,
        "tools": [tool("read"), cached_tool],
        "system": [
            { "type": "text", "text": "You are a coding agent.", "cache_control": { "type": "ephemeral", "ttl": "1h" } },
            { "type": "text", "text": "Today is Friday." },
        ],
        "messages": [
            { "role": "user", "content": "find it" },
            { "role": "assistant", "content": [
                { "type": "text", "text": "Searching." },
                { "type": "tool_use", "id": "toolu_1", "name": "search", "input": { "q": "x" } },
            ] },
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "toolu_1",
                  "content": [{ "type": "text", "text": "found", "cache_control": { "type": "ephemeral" } }] },
                { "type": "text", "text": "and now?", "cache_control": { "type": "ephemeral", "ttl": "5m" } },
            ] },
        ],
    });
    let b = wire(parse(body.clone()).expect("valid"));
    let mark = json!({ "type": "ephemeral" });

    assert_eq!(b["tools"][0].get("cache_control"), None);
    assert_eq!(b["tools"][1]["cache_control"], mark);
    // The marked block ends a segment; the rest follows without a breakpoint. A 1 hour ttl is
    // sent as the default cache, which is what pricing bills.
    assert_eq!(
        b["system"],
        json!([
            { "type": "text", "text": "You are a coding agent.", "cache_control": mark },
            { "type": "text", "text": "\nToday is Friday." },
        ])
    );
    assert_eq!(b["messages"][0]["content"], "find it");
    assert_eq!(b["messages"][1]["content"][1].get("cache_control"), None);
    // The adapter sends the tool result and the following text as two user turns; each keeps
    // its own breakpoint.
    let results = &b["messages"][2]["content"];
    assert_eq!(results[0]["type"], "tool_result");
    assert_eq!(results[0]["cache_control"], mark);
    assert_eq!(
        b["messages"][3]["content"],
        json!([{ "type": "text", "text": "and now?", "cache_control": mark }])
    );

    // A resource without a cache-write rate gets no breakpoint and the bytes sent before
    // breakpoints were forwarded, so its cache writes never bill at the plain input rate.
    for pricing in [
        None,
        Some(Pricing {
            input_micros_per_mtok: 1,
            output_micros_per_mtok: 1,
            cache_read_micros_per_mtok: Some(1),
            cache_write_micros_per_mtok: None,
            reasoning_micros_per_mtok: None,
        }),
    ] {
        let b = wire_for(parse(body.clone()).expect("valid"), pricing.as_ref());
        assert!(!b.to_string().contains("cache_control"), "{b}");
        assert_eq!(b["system"], "You are a coding agent.\nToday is Friday.");
        assert_eq!(b["messages"][3]["content"], "and now?");
    }
}

#[test]
fn unmarked_requests_keep_their_wire_shape() {
    let body = json!({
        "model": "claude-test", "max_tokens": 16,
        "system": [{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }],
        "messages": [{ "role": "user", "content": [{ "type": "text", "text": "hi", "cache_control": null }] }],
    });
    let p = parse(body).expect("valid");
    assert!(p.system_segments.is_empty() && p.cache.is_empty());
    let b = wire(p);
    assert_eq!(b["system"], "a\nb");
    assert_eq!(b["messages"][0]["content"], "hi");
}

#[test]
fn a_mark_on_an_earlier_block_lands_on_its_message() {
    let body = json!({
        "model": "claude-test", "max_tokens": 16,
        "messages": [{ "role": "user", "content": [
            { "type": "text", "text": "one", "cache_control": { "type": "ephemeral" } },
            { "type": "text", "text": "two" },
        ] }],
    });
    let b = wire(parse(body).expect("valid"));
    assert_eq!(
        b["messages"][0]["content"],
        json!([{ "type": "text", "text": "one\ntwo", "cache_control": { "type": "ephemeral" } }])
    );
}

#[test]
fn limits_breakpoints_and_ignores_unknown_shapes() {
    let marked =
        |text: &str| json!({ "type": "text", "text": text, "cache_control": { "type": "ephemeral" } });
    let five = json!({
        "model": "claude-test", "max_tokens": 16,
        "system": [marked("a"), marked("b"), marked("c"), marked("d")],
        "messages": [{ "role": "user", "content": [marked("e")] }],
    });
    let err = parse(five).err().expect("five breakpoints");
    assert_eq!(err.field.as_deref(), Some("/messages/0/content/0/cache_control"));

    // Shapes the gateway does not know set no breakpoint, as before breakpoints were forwarded;
    // known extra keys pass with the breakpoint and are not forwarded.
    for (value, kept) in [
        (json!({ "type": "persistent" }), false),
        (json!("ephemeral"), false),
        (json!({ "type": "ephemeral", "ttl": "1h", "scope": "x" }), true),
    ] {
        let body = json!({
            "model": "claude-test", "max_tokens": 16,
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "x", "cache_control": value }] }],
        });
        let p = parse(body).expect("accepted");
        assert_eq!(p.cache.message(0), kept, "{value}");
    }

    // Top-level `cache_control` (automatic caching) marks the last message.
    let auto = json!({
        "model": "claude-test", "max_tokens": 16, "cache_control": { "type": "ephemeral" },
        "messages": [{ "role": "user", "content": "a" }, { "role": "assistant", "content": "b" }],
    });
    let b = wire(parse(auto).expect("valid"));
    assert_eq!(b["messages"][0]["content"], "a");
    assert_eq!(
        b["messages"][1]["content"],
        json!([{ "type": "text", "text": "b", "cache_control": { "type": "ephemeral" } }])
    );
}

#[test]
fn breakpoints_leave_the_idempotency_hash_as_main_computed_it() {
    let body = |mark: Value| {
        json!({
            "model": "claude-test", "max_tokens": 16,
            "tools": [{ "name": "search", "input_schema": { "type": "object" }, "cache_control": mark }],
            "system": [
                { "type": "text", "text": "a", "cache_control": mark },
                { "type": "text", "text": "b" },
            ],
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "hi", "cache_control": mark }] }],
        })
    };
    let marked = parse(body(json!({ "type": "ephemeral" }))).expect("valid");
    let plain = parse(body(Value::Null)).expect("valid");
    assert!(!marked.cache.is_empty() && !marked.system_cache.is_empty());
    let hash = request_hash("2023-06-01", &marked).expect("hash");
    assert_eq!(hash, request_hash("2023-06-01", &plain).expect("hash"));

    // The tuple main hashed, with main's system join (blocks joined by a newline).
    let main = serde_json::to_vec(&(
        "anthropic.messages.v1",
        "2023-06-01",
        "claude-test",
        Some("a\nb"),
        &plain.messages,
        &plain.tools,
        &plain.tool_choice,
        plain.parallel_tool_calls,
        &plain.provider_options,
        16u32,
        false,
    ))
    .expect("json");
    assert_eq!(hash, kernel::sha256_hex(main));
}
