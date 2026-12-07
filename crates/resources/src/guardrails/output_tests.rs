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
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    let (_, mut rx) = mpsc::channel(1);
    let mut pending = VecDeque::from([
        StreamMsg::Usage {
            usage_json: Value::Null,
            input_tokens: None,
            output_tokens: None,
            breakdown: TokenBreakdown::default(),
        },
        StreamMsg::Drain(ack_tx),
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
    assert!(ack_rx.await.is_ok());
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

    // 1. guard_stream: Drain resolves cleanly on healthy streams.
    let (ok_ack_tx, ok_ack_rx) = tokio::sync::oneshot::channel();
    let (tx_ok, rx_ok) = mpsc::channel(4);
    tx_ok.send(StreamMsg::Delta("ok".into())).await.expect("send");
    tx_ok.send(StreamMsg::Drain(ok_ack_tx)).await.expect("send");
    tx_ok
        .send(StreamMsg::Done {
            finish_reason: Some("stop"),
            native: None,
        })
        .await
        .expect("send");
    let mut s_ok = Box::pin(guard_stream(
        rx_ok,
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
            abort: None,
        },
    ));
    assert!(matches!(s_ok.next().await, Some(GuardedEvent::Delta(_))));
    assert!(matches!(s_ok.next().await, Some(GuardedEvent::Done { .. })));
    assert!(ok_ack_rx.await.is_ok());

    // 2. guard_stream: BufferLimitExceeded -> ConsumerAbort::ContentFilter + drops queued Drain(ack).
    let abort_buf = StreamAbort::default();
    let (buf_ack_tx, buf_ack_rx) = tokio::sync::oneshot::channel();
    let (tx_buf, rx_buf) = mpsc::channel(4);
    tx_buf
        .send(StreamMsg::Delta("a".repeat(MAX_EVAL_BYTES + 1)))
        .await
        .expect("send");
    tx_buf.send(StreamMsg::Drain(buf_ack_tx)).await.expect("send");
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
    assert!(buf_ack_rx.await.is_err());
    assert!(s_buf.next().await.is_none());

    // 3. guard_stream: delta.index >= MAX_TOOLS -> ConsumerAbort::UpstreamFailed + drops queued Drain(ack).
    let abort_tool = StreamAbort::default();
    let (tool_ack_tx, tool_ack_rx) = tokio::sync::oneshot::channel();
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
    tx_tool.send(StreamMsg::Drain(tool_ack_tx)).await.expect("send");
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
    assert!(tool_ack_rx.await.is_err());

    // 4. collect_guarded_stream: BufferLimitExceeded & MAX_TOOLS set ConsumerAbort and drain queued Drain(ack).
    let abort_c_buf = StreamAbort::default();
    let (c_buf_ack_tx, c_buf_ack_rx) = tokio::sync::oneshot::channel();
    let (tx_c_buf, mut rx_c_buf) = mpsc::channel(2);
    tx_c_buf.send(StreamMsg::Drain(c_buf_ack_tx)).await.expect("send");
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
    assert!(c_buf_ack_rx.await.is_err());

    let abort_c_tool = StreamAbort::default();
    let (c_tool_ack_tx, c_tool_ack_rx) = tokio::sync::oneshot::channel();
    let (tx_c_tool, mut rx_c_tool) = mpsc::channel(2);
    tx_c_tool
        .send(StreamMsg::Drain(c_tool_ack_tx))
        .await
        .expect("send");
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
    assert!(c_tool_ack_rx.await.is_err());
}
