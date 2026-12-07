use super::*;

#[tokio::test]
async fn collected_output_preserves_missing_usage() {
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .expect("lazy pool");
    let guard = OutputGuardRef {
        db: &db,
        metrics: &ProcessMetrics::new(),
        request_id: Uuid::nil(),
        app_id: "app",
        principal_id: Uuid::nil(),
        api_key_id: None,
        policies: &[],
        response_format: None,
        abort: None,
    };
    let (_, mut rx) = mpsc::channel(1);
    let mut pending = VecDeque::from([
        StreamMsg::Usage {
            usage_json: Value::Null,
            input_tokens: None,
            output_tokens: None,
            breakdown: TokenBreakdown::default(),
        },
        StreamMsg::Done {
            finish_reason: Some("stop"),
            native: None,
        },
    ]);
    assert!(matches!(
        collect_guarded_stream(&mut rx, &mut pending, guard).await,
        CollectedOutput::Ok {
            input_tokens: None,
            output_tokens: None,
            ..
        }
    ));
}

fn dummy_output_policies() -> Arc<[PolicySpec]> {
    Arc::from([PolicySpec::new(
        "out-p".into(),
        "Out".into(),
        crate::guardrails::engine::GuardrailStage::Output,
        crate::guardrails::engine::GuardrailAction::Audit,
        true,
        vec![crate::guardrails::engine::GuardrailRule::PromptInjection],
        None,
    )])
}

#[tokio::test]
async fn stream_abort_records_buffer_limit_and_tool_index_overflow_in_stream_and_collect() {
    use futures::StreamExt;

    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .expect("lazy pool");
    let metrics = Arc::new(ProcessMetrics::new());
    let policies = dummy_output_policies();

    // 1. guard_stream: BufferLimitExceeded -> ConsumerAbort::ContentFilter + drops rx.
    let abort_buf = StreamAbort::default();
    let (tx_buf, rx_buf) = mpsc::channel(4);
    tx_buf
        .send(StreamMsg::Delta("a".repeat(MAX_EVAL_BYTES + 1)))
        .await
        .expect("send");
    let mut s_buf = Box::pin(guard_stream(
        rx_buf,
        VecDeque::new(),
        OutputGuardCtx {
            db: db.clone(),
            metrics: metrics.clone(),
            request_id: Uuid::nil(),
            app_id: "app".into(),
            principal_id: Uuid::nil(),
            api_key_id: None,
            policies: policies.clone(),
            response_format: None,
            abort: Some(abort_buf.clone()),
        },
    ));
    assert!(matches!(
        s_buf.next().await,
        Some(GuardedEvent::BufferLimitExceeded)
    ));
    assert_eq!(abort_buf.get(), ConsumerAbort::ContentFilter);
    assert!(s_buf.next().await.is_none());

    // 2. guard_stream: delta.index >= MAX_TOOLS -> ConsumerAbort::UpstreamFailed.
    let abort_tool = StreamAbort::default();
    let (tx_tool, rx_tool) = mpsc::channel(4);
    tx_tool
        .send(StreamMsg::ToolCallDelta(ToolCallDelta {
            index: MAX_TOOLS,
            id: None,
            name: None,
            arguments_delta: "{}".into(),
            thought_signature: None,
        }))
        .await
        .expect("send");
    let mut s_tool = Box::pin(guard_stream(
        rx_tool,
        VecDeque::new(),
        OutputGuardCtx {
            db: db.clone(),
            metrics: metrics.clone(),
            request_id: Uuid::nil(),
            app_id: "app".into(),
            principal_id: Uuid::nil(),
            api_key_id: None,
            policies: Arc::from([]),
            response_format: None,
            abort: Some(abort_tool.clone()),
        },
    ));
    assert!(matches!(
        s_tool.next().await,
        Some(GuardedEvent::StreamError("upstream_failed"))
    ));
    assert_eq!(abort_tool.get(), ConsumerAbort::UpstreamFailed);

    // 3. collect_guarded_stream: BufferLimitExceeded & MAX_TOOLS set expected ConsumerAbort.
    let abort_c_buf = StreamAbort::default();
    let (_, mut rx_c_buf) = mpsc::channel(1);
    let mut pend_c_buf = VecDeque::from([StreamMsg::Delta("a".repeat(MAX_EVAL_BYTES + 1))]);
    let g_buf = OutputGuardRef {
        db: &db,
        metrics: &metrics,
        request_id: Uuid::nil(),
        app_id: "app",
        principal_id: Uuid::nil(),
        api_key_id: None,
        policies: &policies,
        response_format: None,
        abort: Some(&abort_c_buf),
    };
    assert!(matches!(
        collect_guarded_stream(&mut rx_c_buf, &mut pend_c_buf, g_buf).await,
        CollectedOutput::BufferLimitExceeded
    ));
    assert_eq!(abort_c_buf.get(), ConsumerAbort::ContentFilter);

    let abort_c_tool = StreamAbort::default();
    let (_, mut rx_c_tool) = mpsc::channel(1);
    let mut pend_c_tool = VecDeque::from([StreamMsg::ToolCallDelta(ToolCallDelta {
        index: MAX_TOOLS,
        id: None,
        name: None,
        arguments_delta: "{}".into(),
        thought_signature: None,
    })]);
    let g_tool = OutputGuardRef {
        db: &db,
        metrics: &metrics,
        request_id: Uuid::nil(),
        app_id: "app",
        principal_id: Uuid::nil(),
        api_key_id: None,
        policies: &[],
        response_format: None,
        abort: Some(&abort_c_tool),
    };
    assert!(matches!(
        collect_guarded_stream(&mut rx_c_tool, &mut pend_c_tool, g_tool).await,
        CollectedOutput::StreamError("upstream_failed")
    ));
    assert_eq!(abort_c_tool.get(), ConsumerAbort::UpstreamFailed);
}
