use super::*;
use crate::model::{ConsumerAbort, StreamAbort, ToolCallDelta};

fn test_fold() -> StreamFold {
    StreamFold {
        inner: Some(Box::pin(futures::stream::empty())),
        abort: StreamAbort::default(),
        queue: VecDeque::new(),
        id: "msg_test".into(),
        model: "m1".into(),
        initial_input_tokens: 42,
        started: false,
        active_block: None,
        tool_blocks: Vec::new(),
        next_block_index: 0,
        saw_tool_calls: false,
        finished: false,
        input_tokens: 42,
        output_tokens: 5,
        breakdown: TokenBreakdown::default(),
    }
}

#[test]
fn usage_input_tokens_exclude_clamped_cache_counts() {
    // (total input, cache write, cache read) -> wire usage. OpenAI-compatible and Gemini report
    // reads only; Anthropic and Bedrock report both; Cohere and the fixture report neither.
    for (total, cache_write, cache_read, want) in [
        (
            800,
            Some(200),
            Some(500),
            json!({"cache_creation_input_tokens":200,"cache_read_input_tokens":500,"input_tokens":100,"output_tokens":5}),
        ),
        (
            200,
            None,
            Some(120),
            json!({"cache_read_input_tokens":120,"input_tokens":80,"output_tokens":5}),
        ),
        (42, None, None, json!({"input_tokens":42,"output_tokens":5})),
        (
            100,
            None,
            Some(500),
            json!({"cache_read_input_tokens":100,"input_tokens":0,"output_tokens":5}),
        ),
        (
            100,
            Some(70),
            Some(50),
            json!({"cache_creation_input_tokens":70,"cache_read_input_tokens":30,"input_tokens":0,"output_tokens":5}),
        ),
        (
            -1,
            None,
            Some(-1),
            json!({"cache_read_input_tokens":0,"input_tokens":0,"output_tokens":5}),
        ),
    ] {
        let breakdown = TokenBreakdown {
            cache_read,
            cache_write,
            reasoning: None,
        };
        assert_eq!(anthropic_usage_json(total, 5, breakdown), want);
    }
}

#[test]
fn interleaved_tool_deltas_and_repeated_ids_keep_distinct_blocks() {
    let mut st = test_fold();
    st.push_tool_delta(ToolCallDelta {
        index: 0,
        id: Some("call_0".into()),
        name: Some("first".into()),
        arguments_delta: "{\"a\":".into(),
        thought_signature: None,
    });
    st.push_tool_delta(ToolCallDelta {
        index: 1,
        id: Some("call_1".into()),
        name: Some("second".into()),
        arguments_delta: "{\"b\":2}".into(),
        thought_signature: None,
    });
    st.push_tool_delta(ToolCallDelta {
        index: 0,
        id: Some("call_0".into()),
        name: Some("first".into()),
        arguments_delta: "1}".into(),
        thought_signature: None,
    });
    st.push_done(Some("tool_calls"));

    let events: Vec<String> = st.queue.into_iter().map(|ev| format!("{ev:?}")).collect();
    let joined = events.join("\n");
    assert!(joined.contains("\\\"input_tokens\\\":42"));
    assert_eq!(joined.matches("\\\"type\\\":\\\"tool_use\\\"").count(), 2);
    assert!(joined.contains("\\\"id\\\":\\\"call_0\\\""));
    assert!(joined.contains("\\\"id\\\":\\\"call_1\\\""));
}

#[test]
fn resumed_closed_tool_block_marks_upstream_failed_and_drops_inner() {
    let mut st = test_fold();
    st.push_tool_delta(ToolCallDelta {
        index: 0,
        id: Some("call_0".into()),
        name: Some("first".into()),
        arguments_delta: "{\"a\":".into(),
        thought_signature: None,
    });
    st.push_text_delta("interleaved".into());
    st.push_tool_delta(ToolCallDelta {
        index: 0,
        id: None,
        name: None,
        arguments_delta: "1}".into(),
        thought_signature: None,
    });

    assert_eq!(st.abort.get(), ConsumerAbort::UpstreamFailed);
    assert!(st.inner.is_none());
    assert!(st.finished);
    let joined: String = st
        .queue
        .into_iter()
        .map(|ev| format!("{ev:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("\\\"type\\\":\\\"error\\\""));
    assert!(joined.contains("\\\"type\\\":\\\"api_error\\\""));
    assert!(joined.contains("Tool call resumed after its content block closed."));
}

fn drain_events(st: &mut StreamFold) -> Vec<String> {
    st.queue.drain(..).map(|ev| format!("{ev:?}")).collect()
}

#[test]
fn split_tool_header_buffers_until_id_and_name_arrive_and_flushes_args_in_order() {
    // 1. id-first, then empty fields ignored, then name completes header.
    let mut st = test_fold();
    st.push_tool_delta(ToolCallDelta {
        index: 0,
        id: Some("call_split".into()),
        name: None,
        arguments_delta: "{\"a\":1,".into(),
        thought_signature: None,
    });
    let early = drain_events(&mut st);
    assert_eq!(early.len(), 1);
    assert!(early[0].contains("message_start"));

    st.push_tool_delta(ToolCallDelta {
        index: 0,
        id: Some(String::new()),
        name: Some(String::new()),
        arguments_delta: "\"b\":".into(),
        thought_signature: None,
    });
    assert!(st.queue.is_empty());

    st.push_tool_delta(ToolCallDelta {
        index: 0,
        id: None,
        name: Some("lookup".into()),
        arguments_delta: "2}".into(),
        thought_signature: None,
    });
    let started = drain_events(&mut st).join("\n");
    assert_eq!(
        started
            .matches("\\\"type\\\":\\\"content_block_start\\\"")
            .count(),
        1
    );
    assert!(started.contains("\\\"type\\\":\\\"tool_use\\\""));
    assert!(started.contains("\\\"id\\\":\\\"call_split\\\""));
    assert!(started.contains("\\\"name\\\":\\\"lookup\\\""));
    let first_arg = started.find(r#"{\\\"a\\\":1,\\\"b\\\":"#).expect("buffered args");
    let second_arg = started
        .find("\\\"partial_json\\\":\\\"2}\\\"")
        .expect("tail args");
    assert!(first_arg < second_arg);

    st.push_done(Some("tool_calls"));
    let done = drain_events(&mut st).join("\n");
    assert!(done.contains("content_block_stop"));
    assert!(done.contains("\\\"stop_reason\\\":\\\"tool_use\\\""));
    assert!(done.contains("message_stop"));
    assert_eq!(st.abort.get(), ConsumerAbort::None);

    // 2. Leading text, then name-first, then id completes header at block index 1.
    let mut st2 = test_fold();
    st2.push_text_delta("hello".into());
    st2.push_tool_delta(ToolCallDelta {
        index: 0,
        id: None,
        name: Some("calc".into()),
        arguments_delta: "{\"x\":".into(),
        thought_signature: None,
    });
    let pre_id = drain_events(&mut st2).join("\n");
    assert!(pre_id.contains("content_block_stop"));
    assert!(!pre_id.contains("\\\"type\\\":\\\"tool_use\\\""));

    st2.push_tool_delta(ToolCallDelta {
        index: 0,
        id: Some("call_calc".into()),
        name: None,
        arguments_delta: "3}".into(),
        thought_signature: None,
    });
    st2.push_done(Some("tool_calls"));
    let rest = drain_events(&mut st2).join("\n");
    assert!(rest.contains("\\\"index\\\":1"));
    assert!(rest.contains("\\\"id\\\":\\\"call_calc\\\""));
    assert!(rest.contains("\\\"name\\\":\\\"calc\\\""));
    let buf_pos = rest.find(r#"{\\\"x\\\":"#).expect("buffered x");
    let tail_pos = rest.find("\\\"partial_json\\\":\\\"3}\\\"").expect("tail 3}");
    assert!(buf_pos < tail_pos);
    assert!(rest.contains("\\\"stop_reason\\\":\\\"tool_use\\\""));
    assert_eq!(st2.abort.get(), ConsumerAbort::None);
}

#[test]
fn incomplete_tool_header_at_done_or_block_switch_marks_upstream_failed() {
    let assert_aborted = |st: &StreamFold, expected_tool_starts: usize| {
        assert_eq!(st.abort.get(), ConsumerAbort::UpstreamFailed);
        assert!(st.inner.is_none());
        assert!(st.finished);
        let joined: String = st
            .queue
            .iter()
            .map(|ev| format!("{ev:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            joined.matches("\\\"type\\\":\\\"tool_use\\\"").count(),
            expected_tool_starts,
            "{joined}"
        );
        assert!(!joined.contains("message_delta"), "{joined}");
        assert!(!joined.contains("message_stop"), "{joined}");
        assert!(joined.contains("\\\"type\\\":\\\"error\\\""), "{joined}");
        assert!(joined.contains("\\\"type\\\":\\\"api_error\\\""), "{joined}");
        assert!(
            joined.contains("Tool call missing required id or name."),
            "{joined}"
        );
        joined
    };

    // Case A: id only before done.
    let mut id_only = test_fold();
    id_only.push_tool_delta(ToolCallDelta {
        index: 0,
        id: Some("call_only".into()),
        name: None,
        arguments_delta: "{\"a\":1}".into(),
        thought_signature: None,
    });
    id_only.push_done(Some("tool_calls"));
    assert_aborted(&id_only, 0);

    // Case B: name only before done.
    let mut name_only = test_fold();
    name_only.push_tool_delta(ToolCallDelta {
        index: 0,
        id: None,
        name: Some("only_name".into()),
        arguments_delta: "{\"a\":1}".into(),
        thought_signature: None,
    });
    name_only.push_done(Some("tool_calls"));
    assert_aborted(&name_only, 0);

    // Case C: complete tool 0 followed by incomplete tool 1 before done.
    let mut interleaved = test_fold();
    interleaved.push_tool_delta(ToolCallDelta {
        index: 0,
        id: Some("call_0".into()),
        name: Some("first".into()),
        arguments_delta: "{}".into(),
        thought_signature: None,
    });
    interleaved.push_tool_delta(ToolCallDelta {
        index: 1,
        id: Some("call_1".into()),
        name: None,
        arguments_delta: "{\"b\":2}".into(),
        thought_signature: None,
    });
    interleaved.push_done(Some("tool_calls"));
    assert_aborted(&interleaved, 1);

    // Case D: leading text, incomplete tool 0, then trailing text aborts without emitting trailing text.
    let mut block_switch = test_fold();
    block_switch.push_text_delta("before".into());
    block_switch.push_tool_delta(ToolCallDelta {
        index: 0,
        id: Some("call_partial".into()),
        name: None,
        arguments_delta: "{}".into(),
        thought_signature: None,
    });
    block_switch.push_text_delta("after".into());
    let out = assert_aborted(&block_switch, 0);
    assert!(out.contains("before"));
    assert!(!out.contains("after"));
}
