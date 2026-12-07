use std::io::Write;

use super::{
    Measure, Pricing, TOKENS_PER_MESSAGE, TOKENS_PER_REPLY, TokenBreakdown, TokenCounter, chat_input_tokens,
    chat_tokens, cost_micros, request_input_bound, reservation_cost_micros, settled_cost_micros, text_bound,
    text_tokens,
};
use crate::model::{GenerateRequest, Message, ResponseFormat, ResponseSchema, Role, ToolDefinition};
use serde_json::json;

#[test]
fn estimates_never_fall_below_one_token_per_non_word_character() {
    assert_eq!(text_tokens(["hello world"]), 4);
    assert_eq!(text_tokens(["a1a1a1"]), 6, "letters and digits split apart");
    assert_eq!(text_tokens(["a b c"]), 3, "one letter after each space");
    assert_eq!(text_tokens(["1234567"]), 3, "digits in groups of three");
    assert_eq!(text_tokens(["{\"a\":1}"]), 7, "punctuation counts a token each");
    let cjk = "東京都の天気は晴れです";
    assert!(text_tokens([cjk]) >= cjk.chars().count() as i64);
    assert!(text_tokens(["🙂🙂"]) >= 2);
    assert_eq!(
        chat_tokens(["hello world"]),
        4 + 4 + 3,
        "message overhead and reply priming"
    );
}

#[test]
fn cache_and_reasoning_pricing_reserves_conservatively_and_settles_accurately() {
    let pricing = Pricing {
        input_micros_per_mtok: 3_000_000,
        output_micros_per_mtok: 15_000_000,
        cache_read_micros_per_mtok: Some(300_000),
        cache_write_micros_per_mtok: Some(3_750_000),
        reasoning_micros_per_mtok: Some(20_000_000),
    };
    assert_eq!(
        reservation_cost_micros(&pricing, 1_000_000, 1_000_000),
        23_750_000
    );
    assert_eq!(cost_micros(&pricing, 1_000_000, 1_000_000), 18_000_000);
    let settled = settled_cost_micros(
        &pricing,
        1_000_000,
        1_000_000,
        TokenBreakdown {
            cache_read: Some(800_000),
            cache_write: Some(100_000),
            reasoning: Some(400_000),
        },
    );
    assert_eq!(settled, 17_915_000);
    let clamped = settled_cost_micros(
        &pricing,
        1_000_000,
        500_000,
        TokenBreakdown {
            cache_read: Some(900_000),
            cache_write: Some(900_000),
            reasoning: Some(900_000),
        },
    );
    assert_eq!(clamped, 13_405_000);
}

#[test]
fn chat_input_tokens_and_unresolved_bound_count_parallel_results_and_named_choice() {
    use crate::model::{ToolCall, ToolChoice};

    let base_req = GenerateRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::text(Role::User, "Weather?")],
        max_tokens: 32,
        request_hash: "h".into(),
        response_format: None,
        provider_options: None,
        tools: vec![ToolDefinition {
            name: "get_weather".into(),
            description: Some("Weather".into()),
            parameters: json!({"type":"object"}),
            strict: None,
        }],
        tool_choice: None,
        parallel_tool_calls: None,
        trace: None,
        cache: Default::default(),
        sampling: Default::default(),
    };
    let base_est = super::chat_input_tokens(None, &base_req.messages, &base_req.tools, None, None);
    let base_bound = super::request_input_bound(&base_req);

    let named = Some(ToolChoice::Named {
        name: "get_weather".into(),
    });
    let with_named = GenerateRequest {
        tool_choice: named.clone(),
        ..base_req
    };
    let named_est = super::chat_input_tokens(
        None,
        &with_named.messages,
        &with_named.tools,
        named.as_ref(),
        None,
    );
    let named_bound = super::request_input_bound(&with_named);
    assert!(named_est > base_est, "named tool_choice must raise estimate");
    assert!(
        named_bound
            >= base_bound
                .saturating_add(11)
                .saturating_add(super::TOKENS_PER_MESSAGE),
        "named tool_choice must raise unresolved bound"
    );

    let mut parallel_msgs = with_named.messages.clone();
    parallel_msgs.push(Message {
        role: Role::Assistant,
        content: String::new(),
        tool_calls: vec![
            ToolCall {
                id: "c1".into(),
                name: "get_weather".into(),
                arguments: "{\"city\":\"SEA\"}".into(),
                thought_signature: Some("sig1".into()),
            },
            ToolCall {
                id: "c2".into(),
                name: "get_weather".into(),
                arguments: "{\"city\":\"NYC\"}".into(),
                thought_signature: None,
            },
        ],
        tool_call_id: None,
        tool_name: None,
    });
    parallel_msgs.push(Message {
        role: Role::Tool,
        content: "54F".into(),
        tool_calls: Vec::new(),
        tool_call_id: Some("c1".into()),
        tool_name: None,
    });
    parallel_msgs.push(Message {
        role: Role::Tool,
        content: "45F".into(),
        tool_calls: Vec::new(),
        tool_call_id: Some("c2".into()),
        tool_name: None,
    });
    let parallel_req = GenerateRequest {
        messages: parallel_msgs,
        ..with_named
    };
    let par_bound = super::request_input_bound(&parallel_req);
    // Both tool results resolve "get_weather" from assistant tool_calls so Gemini's repeated
    // functionResponse.name is accounted even when m.tool_name is None.
    assert!(
        par_bound >= named_bound.saturating_add(26),
        "parallel tool results and thought signature must be counted in bound"
    );
    let base_bound_before = super::request_input_bound(&parallel_req);
    let with_json_obj = GenerateRequest {
        response_format: Some(crate::model::ResponseFormat::JsonObject),
        ..parallel_req
    };
    let delta = super::request_input_bound(&with_json_obj).saturating_sub(base_bound_before);
    assert!(
        delta >= r#"{"type":"json_object"}"#.len() as i64,
        "unresolved bound must cover serialized json_object overhead (delta={delta})"
    );
}

#[test]
fn streamed_chat_json_matches_materialized_estimate_and_bound() {
    let parameters = json!({
        "type": "object",
        "properties": {
            "data": {"enum": ["東京🙂\n\t\"\\", {"enabled": true}, false, -12345, 0.125]},
        },
    });
    let tool_json = parameters.to_string();
    let mut req = GenerateRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::text(Role::User, "Give me the data.")],
        max_tokens: 32,
        request_hash: "h".into(),
        response_format: None,
        provider_options: None,
        tools: vec![ToolDefinition {
            name: "fetch_data".into(),
            description: Some("Fetch data".into()),
            parameters: parameters.clone(),
            strict: None,
        }],
        tool_choice: None,
        parallel_tool_calls: None,
        trace: None,
        cache: Default::default(),
        sampling: Default::default(),
    };
    let mut formats = vec![
        (None, None),
        (
            Some(ResponseFormat::JsonObject),
            Some(json!({"type": "json_object"})),
        ),
    ];
    for description in [None, Some("結果🙂 \"quoted\"\n")] {
        for strict in [false, true] {
            let schema = ResponseSchema {
                name: "data".into(),
                description: description.map(str::to_owned),
                schema: parameters.clone(),
                strict,
            };
            let wire = json!({"type": "json_schema", "json_schema": schema});
            formats.push((Some(ResponseFormat::JsonSchema(schema)), Some(wire)));
        }
    }

    for (format, wire) in formats {
        let wire = wire.map(|value| value.to_string());
        let texts = ["Give me the data.", "fetch_data", "Fetch data", &tool_json]
            .into_iter()
            .chain(wire.as_deref());
        let overhead = TOKENS_PER_REPLY + (2 + i64::from(wire.is_some())) * TOKENS_PER_MESSAGE;
        req.response_format = format;
        assert_eq!(
            chat_input_tokens(
                None,
                &req.messages,
                &req.tools,
                None,
                req.response_format.as_ref()
            ),
            text_tokens(texts.clone()) + overhead,
            "estimate for {wire:?}"
        );
        assert_eq!(
            request_input_bound(&req),
            text_bound(texts) + overhead,
            "bound for {wire:?}"
        );
    }
}

#[test]
fn token_counter_keeps_runs_across_byte_chunks() {
    let text = "longword1234567     中🙂!\tending";
    let mut counter = TokenCounter::default();
    for chunk in text.as_bytes().chunks(1) {
        assert_eq!(counter.write(chunk).ok(), Some(chunk.len()));
    }
    assert_eq!(counter.finish(), text_tokens([text]));
    assert_eq!(text_tokens([text]), 17);
    assert_eq!(text_tokens(["ab", "cd"]), 2);
}
