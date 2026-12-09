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
