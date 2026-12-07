use super::*;

#[test]
fn maps_parts_usage_and_a_clean_end() {
    let mut d = Events::new();
    let mut out = Vec::new();
    for line in [
        r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Hi"},{"text":"plan","thought":true}]}}],"usageMetadata":{"promptTokenCount":5}}"#,
        r#"data: {"candidates":[{"content":{"parts":[{"text":" there"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2,"thoughtsTokenCount":3}}"#,
    ] {
        out.extend(d.line(line.as_bytes()));
    }
    out.extend(d.end());
    let ok: Vec<_> = out.into_iter().map(|r| r.expect("ok")).collect();
    assert_eq!(
        ok,
        vec![
            ProviderEvent::Delta("Hi".into()),
            ProviderEvent::Delta(" there".into()),
            Native::event(Some("STOP"), &[]),
            Native::event(None, &[("thoughtsTokenCount", 3)]),
            ProviderEvent::Usage { input: 5, output: 5 },
            ProviderEvent::Done,
        ]
    );
    // No finish reason: the end adds nothing, so the caller records the stream as ended early.
    let mut d = Events::new();
    d.line(br#"data: {"candidates":[{"content":{"parts":[{"text":"x"}]}}]}"#);
    assert!(d.end().is_empty());
    // Usage without both counts is no usage: the stream ends `Done` and stays unresolved.
    let mut d = Events::new();
    d.line(br#"data: {"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":"x","candidatesTokenCount":1}}"#);
    assert!(matches!(d.end().as_slice(), [Ok(ProviderEvent::Done)]));
    // A thinking model that spent the cap on thoughts: no candidate count after the finish.
    let mut d = Events::new();
    d.line(br#"data: {"candidates":[{"finishReason":"MAX_TOKENS"}],"usageMetadata":{"promptTokenCount":7,"thoughtsTokenCount":40}}"#);
    assert_eq!(
        d.end().into_iter().map(|r| r.expect("ok")).collect::<Vec<_>>(),
        vec![
            Native::event(None, &[("thoughtsTokenCount", 40)]),
            ProviderEvent::Usage { input: 7, output: 40 },
            ProviderEvent::Done,
        ]
    );
    // Before any finish reason, a missing candidate count is still no usage.
    let mut d = Events::new();
    d.line(br#"data: {"candidates":[{"content":{"parts":[{"text":"x"}]}}],"usageMetadata":{"promptTokenCount":7}}"#);
    d.line(br#"data: {"candidates":[{"finishReason":"STOP"}]}"#);
    assert!(matches!(d.end().as_slice(), [Ok(ProviderEvent::Done)]));
}

#[test]
fn trailing_usage_cannot_split_native_counts_from_the_winning_totals() {
    let first = br#"data: {"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":8,"cachedContentTokenCount":3,"thoughtsTokenCount":2}}"#;
    for trailing in [
        r#"{"promptTokenCount":9,"candidatesTokenCount":2,"cachedContentTokenCount":1,"thoughtsTokenCount":1}"#,
        r#"{"promptTokenCount":6,"candidatesTokenCount":5,"cachedContentTokenCount":1,"thoughtsTokenCount":5}"#,
        r#"{"cachedContentTokenCount":1}"#,
    ] {
        let mut d = Events::new();
        let line = format!(r#"data: {{"usageMetadata":{trailing}}}"#);
        let mut events = d.line(first);
        events.extend(d.line(line.as_bytes()));
        events.extend(d.end());
        assert_eq!(
            events.into_iter().map(|r| r.expect("ok")).collect::<Vec<_>>(),
            [
                Native::event(Some("STOP"), &[]),
                Native::event(None, &[("cachedContentTokenCount", 3), ("thoughtsTokenCount", 2)]),
                ProviderEvent::Usage { input: 7, output: 10 },
                ProviderEvent::Done,
            ],
            "{trailing}",
        );
    }
}

#[test]
fn a_blocked_prompt_finishes_as_a_content_filter_with_usage() {
    let run = |lines: &[&str]| -> Vec<_> {
        let mut d = Events::new();
        let mut out: Vec<_> = lines.iter().flat_map(|l| d.line(l.as_bytes())).collect();
        out.extend(d.end());
        out.into_iter().map(|r| r.expect("ok")).collect()
    };
    let finish = |r: &str| Native::event(Some(r), &[]);
    for reason in ["SAFETY", "BLOCKLIST", "PROHIBITED_CONTENT", "IMAGE_SAFETY"] {
        let block = format!(
            r#"data: {{"promptFeedback":{{"blockReason":"{reason}"}},"usageMetadata":{{"promptTokenCount":7}}}}"#
        );
        assert_eq!(
            run(&[&block]),
            vec![
                finish(reason),
                ProviderEvent::Usage { input: 7, output: 0 },
                ProviderEvent::Done
            ]
        );
        assert_eq!(crate::model::native::normalize(reason), "content_filter");
    }
    // A blocked prompt without usage ends `Done` with none, so the ledger holds it unresolved.
    let block = r#"data: {"candidates":[],"promptFeedback":{"blockReason":"SAFETY"}}"#;
    let incomplete = r#"data: {"usageMetadata":{"cachedContentTokenCount":1}}"#;
    assert_eq!(
        run(&[block, incomplete]),
        vec![finish("SAFETY"), ProviderEvent::Done]
    );
    let reported = r#"data: {"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":0,"cachedContentTokenCount":3}}"#;
    assert_eq!(
        run(&[block, reported, incomplete]),
        vec![
            finish("SAFETY"),
            Native::event(None, &[("cachedContentTokenCount", 3)]),
            ProviderEvent::Usage { input: 7, output: 0 },
            ProviderEvent::Done,
        ]
    );
    // Any other block reason, or feedback that blocks nothing, is not a finish.
    for feedback in [
        r#"{"blockReason":"OTHER"}"#,
        r#"{"blockReason":"BLOCK_REASON_UNSPECIFIED"}"#,
        r#"{"blockReason":"NEW_REASON"}"#,
        r#"{"blockReason":"STOP"}"#,
        r#"{"safetyRatings":[]}"#,
    ] {
        let line =
            format!(r#"data: {{"promptFeedback":{feedback},"usageMetadata":{{"promptTokenCount":7}}}}"#);
        assert!(run(&[&line]).is_empty(), "{feedback}");
    }
    // A candidate decides the finish, whichever chunk carries the feedback.
    let stop = r#"data: {"candidates":[{"finishReason":"STOP"}],"promptFeedback":{"blockReason":"SAFETY"}}"#;
    assert_eq!(run(&[stop, block]), vec![finish("STOP"), ProviderEvent::Done]);
    // A truncated candidate still has no finish before or after a block.
    let text = r#"data: {"candidates":[{"content":{"parts":[{"text":"x"}]}}]}"#;
    let delta = || ProviderEvent::Delta("x".into());
    assert_eq!(run(&[text, block]), vec![delta()]);
    assert_eq!(run(&[block, text]), vec![delta()]);
    let larger = r#"data: {"usageMetadata":{"promptTokenCount":9}}"#;
    assert_eq!(
        run(&[block, reported, larger]),
        vec![
            finish("SAFETY"),
            ProviderEvent::Usage { input: 9, output: 0 },
            ProviderEvent::Done
        ]
    );
    // A candidate after a block keeps the usage the stream already reported, and only that.
    let usage = r#"data: {"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":4}}"#;
    let stop = r#"data: {"candidates":[{"finishReason":"STOP"}]}"#;
    let want = [
        finish("STOP"),
        ProviderEvent::Usage { input: 7, output: 4 },
        ProviderEvent::Done,
    ];
    assert_eq!(run(&[usage, block, stop]), want);
    let blocked =
        r#"data: {"promptFeedback":{"blockReason":"SAFETY"},"usageMetadata":{"promptTokenCount":7}}"#;
    assert_eq!(run(&[blocked, stop]), vec![finish("STOP"), ProviderEvent::Done]);
}

#[test]
fn maps_function_declarations_parallel_order_and_thought_signatures() {
    use crate::model::{Message, ToolCall, ToolDefinition};
    let req = GenerateRequest {
        model: "gemini-2.5-flash".into(),
        system: None,
        messages: vec![
            Message::text(Role::User, "Weather?"),
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "call_a".into(),
                        name: "get_weather".into(),
                        arguments: "{\"city\":\"SEA\"}".into(),
                        thought_signature: Some("sig_abc123".into()),
                    },
                    ToolCall {
                        id: "call_b".into(),
                        name: "get_weather".into(),
                        arguments: "{\"city\":\"NYC\"}".into(),
                        thought_signature: None,
                    },
                ],
                tool_call_id: None,
                tool_name: None,
            },
            // Results supplied in reverse arrival order; Gemini must receive them in call order.
            Message {
                role: Role::Tool,
                content: "45F".into(),
                tool_calls: Vec::new(),
                tool_call_id: Some("call_b".into()),
                tool_name: Some("spoofed_name".into()),
            },
            Message {
                role: Role::Tool,
                content: "54F".into(),
                tool_calls: Vec::new(),
                tool_call_id: Some("call_a".into()),
                tool_name: None,
            },
        ],
        max_tokens: 64,
        request_hash: "h".into(),
        response_format: None,
        provider_options: None,
        tools: vec![ToolDefinition {
            name: "get_weather".into(),
            description: None,
            parameters: json!({"type":"object"}),
            strict: None,
        }],
        tool_choice: Some(ToolChoice::Named {
            name: "get_weather".into(),
        }),
        parallel_tool_calls: None,
        trace: None,
        cache: Default::default(),
        sampling: Default::default(),
    };
    let b = body(&req).expect("valid body");
    assert_eq!(b["toolConfig"]["functionCallingConfig"]["mode"], "ANY");
    assert_eq!(b["contents"][1]["parts"][0]["thoughtSignature"], "sig_abc123");
    assert_eq!(
        b["contents"][2]["parts"][0]["functionResponse"]["name"],
        "get_weather"
    );
    assert_eq!(
        b["contents"][2]["parts"][0]["functionResponse"]["response"]["result"],
        "54F"
    );
    assert_eq!(
        b["contents"][2]["parts"][1]["functionResponse"]["response"]["result"],
        "45F"
    );
    let mut d1 = Events::new();
    let evs1: Vec<_> = d1
        .line(br#"data: {"candidates":[{"content":{"parts":[{"functionCall":{"name":"get_weather","args":{"city":"SEA","big_id":18446744073709551617}},"thoughtSignature":"sig_xyz"}]},"finishReason":"STOP"}]}"#)
        .into_iter()
        .map(|r| r.expect("ok"))
        .collect();
    let mut d2 = Events::new();
    let evs2: Vec<_> = d2
        .line(br#"data: {"candidates":[{"content":{"parts":[{"functionCall":{"name":"get_weather","args":{"city":"NYC"}}}]},"finishReason":"STOP"}]}"#)
        .into_iter()
        .map(|r| r.expect("ok"))
        .collect();
    match (&evs1[0], &evs2[0]) {
        (ProviderEvent::ToolCallDelta(a), ProviderEvent::ToolCallDelta(b)) => {
            assert_ne!(a.id, b.id, "generated IDs must not collide across turns");
            assert_eq!(a.thought_signature.as_deref(), Some("sig_xyz"));
            assert_eq!(
                a.arguments_delta, r#"{"city":"SEA","big_id":18446744073709551617}"#,
                "Gemini output args must preserve huge integer literals verbatim"
            );
        }
        _ => panic!("expected tool call deltas"),
    }
    assert_eq!(evs1[1], Native::event(Some("tool_calls"), &[]));
    // 400-digit integer inside functionCall.args stays intact via RawValue without f64 overflow.
    let huge = "9".repeat(400);
    let huge_line = r#"data: {"candidates":[{"content":{"parts":[{"functionCall":{"name":"lookup","args":{"huge":__HUGE__}}}]}}]}"#
        .replace("__HUGE__", &huge);
    let mut d3 = Events::new();
    let evs3: Vec<_> = d3
        .line(huge_line.as_bytes())
        .into_iter()
        .map(|r| r.expect("400-digit args must parse via RawValue"))
        .collect();
    match &evs3[0] {
        ProviderEvent::ToolCallDelta(d) => assert_eq!(d.arguments_delta, format!(r#"{{"huge":{huge}}}"#)),
        other => panic!("unexpected event: {other:?}"),
    }
    // Duplicate functionCall key on one part fails closed instead of mixing members.
    let mut d4 = Events::new();
    let dup = d4.line(
        br#"data: {"candidates":[{"content":{"parts":[{"functionCall":{"name":"a","args":{"x":1}},"functionCall":{"name":"b","args":{"y":2}}}]}}]}"#,
    );
    assert!(
        dup.iter().any(Result::is_err),
        "duplicate functionCall must fail closed"
    );
}

#[test]
fn request_body_sets_object_root_schema_for_json_object_format() {
    let req = GenerateRequest {
        model: "gemini-2.5-flash".into(),
        system: None,
        messages: vec![crate::model::Message::text(Role::User, "hi")],
        max_tokens: 32,
        request_hash: "h".into(),
        response_format: Some(crate::model::ResponseFormat::JsonObject),
        provider_options: None,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
        trace: None,
        cache: Default::default(),
        sampling: Default::default(),
    };
    let payload = body(&req).expect("body");
    assert_eq!(
        payload["generationConfig"]["responseMimeType"],
        "application/json"
    );
    assert_eq!(
        payload["generationConfig"]["responseJsonSchema"],
        json!({ "type": "object" })
    );
}
