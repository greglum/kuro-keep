use aws_sdk_bedrockruntime::{
    config::Credentials,
    types::{
        ContentBlockDeltaEvent, ContentBlockStartEvent, ContentBlockStopEvent, ConverseStreamMetadataEvent,
        MessageStopEvent, StopReason, TokenUsage, ToolUseBlockDelta, ToolUseBlockStart,
    },
};

use super::*;
use crate::model::Message;

/// Host-vended credentials (`docs/BEDROCK-CREDENTIALS.md`) need aws-config's `credentials-process` feature,
/// which only fails at run time when missing. The same provider must also see a replaced file.
#[cfg(unix)]
// `ProfileFiles` is a deprecated alias; its replacement is in `aws-runtime`, not a direct dependency.
#[allow(deprecated)]
#[tokio::test]
async fn credential_process_reads_a_replaced_host_file() {
    use aws_config::profile::{
        ProfileFileCredentialsProvider,
        profile_file::{ProfileFileKind, ProfileFiles},
    };
    use aws_credential_types::provider::ProvideCredentials as _;

    let path = std::env::temp_dir().join(format!("mw-credential-process-{}", uuid::Uuid::new_v4()));
    let vend = |key: &str| {
        let body = format!(
            r#"{{"Version":1,"AccessKeyId":"{key}","SecretAccessKey":"s","SessionToken":"t","Expiration":"2099-01-01T00:00:00Z"}}"#
        );
        std::fs::write(&path, body).expect("write credentials");
    };
    let config = format!("[default]\ncredential_process = /bin/cat '{}'\n", path.display());
    let provider = ProfileFileCredentialsProvider::builder()
        .profile_name("default")
        .profile_files(
            ProfileFiles::builder()
                .with_contents(ProfileFileKind::Config, config)
                .build(),
        )
        .build();

    for key in ["AKIDFIRST", "AKIDSECOND"] {
        vend(key);
        let creds = provider.provide_credentials().await.expect("vended credentials");
        assert_eq!(creds.access_key_id(), key);
        assert!(creds.expiry().is_some());
    }
    std::fs::remove_file(&path).expect("remove credentials");
    assert!(
        provider.provide_credentials().await.is_err(),
        "a missing file fails closed"
    );
}

/// Builds the client and a ConverseStream request without sending anything, and verifies
/// unrepresentable numeric schema constraints fail closed as `not_sent` instead of becoming 0.0.
#[test]
fn bedrock_requests_build_with_retries_disabled() {
    let base = aws_sdk_bedrockruntime::Config::builder()
        .credentials_provider(Credentials::new("test", "test", None, None, "unit-test"))
        .http_client(aws_smithy_runtime_api::client::http::http_client_fn(|_, _| {
            panic!("bedrock unit test builds requests without sending HTTP traffic")
        }));
    let conf = client_config(base, "us-west-2".into(), Duration::from_secs(30));
    assert_eq!(conf.retry_config().map(|r| r.max_attempts()), Some(1));
    let client = Client::from_conf(conf);
    let req = GenerateRequest {
        model: "amazon.nova-micro-v1:0".into(),
        system: Some("Be brief.".into()),
        messages: vec![Message::text(Role::User, "hello")],
        max_tokens: 64,
        request_hash: "h".into(),
        response_format: None,
        provider_options: None,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
        trace: None,
        cache: Default::default(),
        sampling: Default::default(),
    };
    let built = Bedrock::converse_request(&client, &req).expect("valid request");
    let input = built.as_input();
    assert_eq!(input.get_model_id().as_deref(), Some("amazon.nova-micro-v1:0"));
    assert_eq!(input.get_messages().as_ref().map(Vec::len), Some(1));
    assert_eq!(
        input.get_inference_config().as_ref().and_then(|c| c.max_tokens()),
        Some(64)
    );
    let tool_req = GenerateRequest {
        tools: vec![crate::model::ToolDefinition {
            name: "get_weather".into(),
            description: Some("Weather".into()),
            parameters: json!({"type":"object"}),
            strict: None,
        }],
        tool_choice: Some(ToolChoice::Named {
            name: "get_weather".into(),
        }),
        ..req
    };
    let built_tools = Bedrock::converse_request(&client, &tool_req).expect("valid tool request");
    let tc = built_tools
        .as_input()
        .get_tool_config()
        .as_ref()
        .expect("tool_config");
    assert_eq!(tc.tools.len(), 1);
    assert!(matches!(tc.tool_choice, Some(BrToolChoice::Tool(_))));

    // Prompt-cache breakpoints become `cachePoint` blocks after the marked unit, for Anthropic
    // models only.
    let cached = GenerateRequest {
        system: Some("Be brief.\n\nRest.".into()),
        cache: crate::model::cache::CacheBreakpoints {
            system: vec!["Be brief.".len()],
            tools: vec![0],
            messages: vec![0],
        },
        ..tool_req
    };
    let nova = Bedrock::converse_request(&client, &cached).expect("valid nova request");
    let nova = nova.as_input();
    // A model without cache points gets the system text unsplit, as without breakpoints.
    assert!(matches!(
        nova.get_system().as_deref(),
        Some([SystemContentBlock::Text(s)]) if s == "Be brief.\n\nRest."
    ));
    assert_eq!(nova.get_tool_config().as_ref().map(|t| t.tools.len()), Some(1));
    let claude = GenerateRequest {
        model: "us.anthropic.claude-sonnet-4-5-20250929-v1:0".into(),
        ..cached
    };
    let built = Bedrock::converse_request(&client, &claude).expect("valid claude request");
    let input = built.as_input();
    let system = input.get_system().as_ref().expect("system");
    assert!(matches!(
        system.as_slice(),
        [SystemContentBlock::Text(a), SystemContentBlock::CachePoint(_), SystemContentBlock::Text(b)]
            if a == "Be brief." && b == "\n\nRest."
    ));
    let tools = &input.get_tool_config().as_ref().expect("tool_config").tools;
    assert!(matches!(
        tools.as_slice(),
        [Tool::ToolSpec(_), Tool::CachePoint(_)]
    ));
    let content = input.get_messages().as_ref().expect("messages")[0].content();
    assert!(matches!(
        content,
        [ContentBlock::Text(_), ContentBlock::CachePoint(_)]
    ));

    let huge_schema: Value =
        serde_json::from_str(&format!(r#"{{"type":"object","minimum":{}}}"#, "9".repeat(400)))
            .expect("valid JSON");
    let err = json_to_document(&huge_schema).expect_err("400-digit schema number must fail closed");
    assert!(
        err.no_charge_proof,
        "document conversion failure happens before dispatch"
    );
}

#[test]
fn bedrock_embed_rejects_negative_and_overflowing_token_counts() {
    let neg = br#"{"embedding":[1.0,2.0],"inputTextTokenCount":-5}"#;
    let err = parse_embed_item(neg, 2).expect_err("negative token count must fail");
    assert!(!err.no_charge_proof);

    let ok = br#"{"embedding":[1.0,2.0],"inputTextTokenCount":12}"#;
    let (vec, count) = parse_embed_item(ok, 2).expect("valid embed item");
    assert_eq!(vec, vec![1.0_f32, 2.0_f32]);
    assert_eq!(count, 12);

    assert!(accumulate_embed_tokens(i64::MAX, 1).is_err());
    assert!(accumulate_embed_tokens(10, -1).is_err());
}

#[test]
fn bedrock_embed_enforces_byte_cap_dimensions_and_finite_floats() {
    let oversized = vec![b'x'; crate::model::embed_cap(1, 2) + 1];
    let err = parse_embed_item(&oversized, 2).expect_err("oversized embed body must fail");
    assert!(!err.no_charge_proof);

    let wrong_dims = br#"{"embedding":[1.0,2.0],"inputTextTokenCount":4}"#;
    let err = parse_embed_item(wrong_dims, 3).expect_err("wrong dimension must fail");
    assert!(!err.no_charge_proof);

    for bad in [
        br#"{"embedding":[1e40,2.0],"inputTextTokenCount":4}"#.as_slice(),
        br#"{"embedding":[-1e40,2.0],"inputTextTokenCount":4}"#.as_slice(),
        br#"{"embedding":[NaN,2.0],"inputTextTokenCount":4}"#.as_slice(),
    ] {
        let err = parse_embed_item(bad, 2).expect_err("non-finite embed float must fail");
        assert!(!err.no_charge_proof);
    }
}

fn tool_start(block_idx: i32, id: &str, name: &str) -> ConverseStreamOutput {
    ConverseStreamOutput::ContentBlockStart(
        ContentBlockStartEvent::builder()
            .content_block_index(block_idx)
            .start(ContentBlockStart::ToolUse(
                ToolUseBlockStart::builder()
                    .tool_use_id(id)
                    .name(name)
                    .build()
                    .expect("tool start"),
            ))
            .build()
            .expect("block start"),
    )
}

fn text_delta(block_idx: i32, text: &str) -> ConverseStreamOutput {
    ConverseStreamOutput::ContentBlockDelta(
        ContentBlockDeltaEvent::builder()
            .content_block_index(block_idx)
            .delta(ContentBlockDelta::Text(text.to_owned()))
            .build()
            .expect("text delta"),
    )
}

fn tool_delta(block_idx: i32, input: &str) -> ConverseStreamOutput {
    ConverseStreamOutput::ContentBlockDelta(
        ContentBlockDeltaEvent::builder()
            .content_block_index(block_idx)
            .delta(ContentBlockDelta::ToolUse(
                ToolUseBlockDelta::builder()
                    .input(input)
                    .build()
                    .expect("tool delta"),
            ))
            .build()
            .expect("block delta"),
    )
}

fn block_stop(block_idx: i32) -> ConverseStreamOutput {
    ConverseStreamOutput::ContentBlockStop(
        ContentBlockStopEvent::builder()
            .content_block_index(block_idx)
            .build()
            .expect("block stop"),
    )
}

fn msg_stop(reason: StopReason) -> ConverseStreamOutput {
    ConverseStreamOutput::MessageStop(
        MessageStopEvent::builder()
            .stop_reason(reason)
            .build()
            .expect("msg stop"),
    )
}

#[test]
fn stream_state_enforces_byte_cap_on_text_and_tool_events() {
    let mut text_cap = StreamState::new(5);
    assert!(text_cap.on_event(text_delta(0, "hello")).is_ok());
    let err = text_cap
        .on_event(text_delta(0, "!"))
        .expect_err("text overflow must fail");
    assert!(!err.no_charge_proof);

    let mut tool_start_cap = StreamState::new(5);
    let err = tool_start_cap
        .on_event(tool_start(0, "id1", "ping"))
        .expect_err("tool start overflow must fail");
    assert!(!err.no_charge_proof);

    let mut tool_delta_cap = StreamState::new(10);
    assert!(tool_delta_cap.on_event(tool_start(0, "id1", "fn")).is_ok());
    let err = tool_delta_cap
        .on_event(tool_delta(0, "{\"k\":1}"))
        .expect_err("tool delta overflow must fail");
    assert!(!err.no_charge_proof);
}

#[test]
fn stream_state_rejects_abnormal_stop_reasons_and_truncated_streams() {
    for bad in [
        StopReason::MalformedModelOutput,
        StopReason::MalformedToolUse,
        StopReason::from("unexpected_reason"),
    ] {
        let mut st = StreamState::new(1024);
        let err = st
            .on_event(msg_stop(bad))
            .expect_err("abnormal stop reason must fail");
        assert!(!err.no_charge_proof);
    }

    for good in [
        StopReason::EndTurn,
        StopReason::ToolUse,
        StopReason::MaxTokens,
        StopReason::StopSequence,
        StopReason::GuardrailIntervened,
        StopReason::ContentFiltered,
        StopReason::ModelContextWindowExceeded,
    ] {
        let mut st = StreamState::new(1024);
        assert!(NORMAL_STOP.contains(&good.as_str()));
        let evs = st.on_event(msg_stop(good)).expect("normal stop");
        assert_eq!(evs.len(), 1);
        assert_eq!(st.on_end().expect("clean eof"), ProviderEvent::Done);
    }

    let mut truncated = StreamState::new(1024);
    truncated.on_event(text_delta(0, "partial")).expect("text");
    let err = truncated.on_end().expect_err("EOF without MessageStop must fail");
    assert!(!err.no_charge_proof);
}

#[test]
fn stream_state_completes_zero_arg_tools_and_preserves_metadata_after_stop() {
    let mut st = StreamState::new(1024);
    let mut events = Vec::new();
    for item in [
        // Block 0: zero-arg tool call (no ToolUse delta before ContentBlockStop).
        tool_start(0, "call_zero", "ping"),
        block_stop(0),
        // Block 1: tool call with empty delta still emits `{}` on stop.
        tool_start(1, "call_empty", "pong"),
        tool_delta(1, ""),
        block_stop(1),
        // Block 2: normal tool call with args delta must not emit duplicate `{}`.
        tool_start(2, "call_args", "weather"),
        tool_delta(2, "{\"city\":\"SEA\"}"),
        block_stop(2),
        msg_stop(StopReason::ToolUse),
        ConverseStreamOutput::Metadata(
            ConverseStreamMetadataEvent::builder()
                .usage(
                    TokenUsage::builder()
                        .input_tokens(10)
                        .output_tokens(6)
                        .total_tokens(16)
                        .cache_read_input_tokens(4)
                        .cache_write_input_tokens(2)
                        .build()
                        .expect("usage"),
                )
                .build(),
        ),
    ] {
        events.extend(st.on_event(item).expect("event"));
    }
    events.push(st.on_end().expect("done"));
    assert_eq!(
        events,
        vec![
            ProviderEvent::ToolCallDelta(ToolCallDelta {
                index: 0,
                id: Some("call_zero".into()),
                name: Some("ping".into()),
                arguments_delta: String::new(),
                thought_signature: None,
            }),
            ProviderEvent::ToolCallDelta(ToolCallDelta {
                index: 0,
                id: None,
                name: None,
                arguments_delta: "{}".into(),
                thought_signature: None,
            }),
            ProviderEvent::ToolCallDelta(ToolCallDelta {
                index: 1,
                id: Some("call_empty".into()),
                name: Some("pong".into()),
                arguments_delta: String::new(),
                thought_signature: None,
            }),
            ProviderEvent::ToolCallDelta(ToolCallDelta {
                index: 1,
                id: None,
                name: None,
                arguments_delta: "{}".into(),
                thought_signature: None,
            }),
            ProviderEvent::ToolCallDelta(ToolCallDelta {
                index: 2,
                id: Some("call_args".into()),
                name: Some("weather".into()),
                arguments_delta: String::new(),
                thought_signature: None,
            }),
            ProviderEvent::ToolCallDelta(ToolCallDelta {
                index: 2,
                id: None,
                name: None,
                arguments_delta: "{\"city\":\"SEA\"}".into(),
                thought_signature: None,
            }),
            Native::event(Some("tool_use"), &[]),
            Native::event(None, &[("cacheReadInputTokens", 4), ("cacheWriteInputTokens", 2)],),
            ProviderEvent::Usage { input: 16, output: 6 },
            ProviderEvent::Done,
        ]
    );
}

#[test]
fn bedrock_error_classification_separates_caller_validation_from_target_faults() {
    use aws_sdk_bedrockruntime::{
        config::http::HttpResponse,
        types::error::{ConverseStreamOutputError, ThrottlingException, ValidationException},
    };
    use aws_smithy_runtime_api::http::StatusCode;
    use aws_smithy_types::body::SdkBody;

    let http_err = |code: u16| {
        let resp = HttpResponse::new(StatusCode::try_from(code).expect("status"), SdkBody::empty());
        classify_http(SdkError::<ValidationException, HttpResponse>::service_error(
            ValidationException::builder().message("bad").build(),
            resp,
        ))
    };
    assert!(!http_err(400).target_fault);
    assert!(!http_err(422).target_fault);
    assert!(http_err(429).target_fault);
    assert!(http_err(500).target_fault);
    assert!(http_err(503).target_fault);

    let constructed =
        classify_http(SdkError::<ValidationException, HttpResponse>::construction_failure("bad input"));
    assert!(constructed.no_charge_proof);
    assert!(!constructed.target_fault);

    let stream_val = classify_stream(SdkError::<ConverseStreamOutputError, ()>::service_error(
        ConverseStreamOutputError::ValidationException(ValidationException::builder().message("bad").build()),
        (),
    ));
    assert!(!stream_val.target_fault);

    let stream_throttle = classify_stream(SdkError::<ConverseStreamOutputError, ()>::service_error(
        ConverseStreamOutputError::ThrottlingException(
            ThrottlingException::builder().message("slow down").build(),
        ),
        (),
    ));
    assert!(stream_throttle.target_fault);
}
