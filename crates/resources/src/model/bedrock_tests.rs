use aws_sdk_bedrockruntime::config::Credentials;

use super::*;
use crate::model::Message;

/// Builds the client and a ConverseStream request without sending anything, and verifies
/// unrepresentable numeric schema constraints fail closed as `not_sent` instead of becoming 0.0.
#[test]
fn bedrock_requests_build_with_retries_disabled() {
    let base = aws_sdk_bedrockruntime::Config::builder().credentials_provider(Credentials::new(
        "test",
        "test",
        None,
        None,
        "unit-test",
    ));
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
    let err = parse_embed_item(neg).expect_err("negative token count must fail");
    assert!(!err.no_charge_proof);

    let ok = br#"{"embedding":[1.0,2.0],"inputTextTokenCount":12}"#;
    let (vec, count) = parse_embed_item(ok).expect("valid embed item");
    assert_eq!(vec, vec![1.0_f32, 2.0_f32]);
    assert_eq!(count, 12);

    assert!(accumulate_embed_tokens(i64::MAX, 1).is_err());
    assert!(accumulate_embed_tokens(10, -1).is_err());
}
