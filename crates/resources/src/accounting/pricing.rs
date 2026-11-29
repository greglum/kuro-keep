//! Token estimation and microdollar pricing for paid model reservations and settlements.

use std::collections::HashMap;

use crate::{
    config::Pricing,
    model::{GenerateRequest, Message, ResponseFormat, TokenBreakdown, ToolChoice, ToolDefinition},
};

/// Chat formatting adds tokens around each message and primes the reply. OpenAI's cookbook
/// ("How to count tokens with tiktoken", section 6) counts 3 per message plus its role (1 for
/// `user`, `system` or `assistant`), and 3 for the reply priming.
pub const TOKENS_PER_MESSAGE: i64 = 4;
pub const TOKENS_PER_REPLY: i64 = 3;

/// Tokens for plain text, an estimate shaped like a BPE pre-tokenizer, which splits letters from
/// digits and keeps digits in groups of at most three: each run of ASCII letters at four bytes a
/// token (at least one), each run of digits at three, extra spaces after the first at four,
/// every other ASCII byte (punctuation, newlines) and every byte of non-ASCII text as a token.
/// Byte-level BPE never yields more tokens than the text has bytes (tiktoken README), so the
/// byte-per-token classes are bounds; letter runs are not (a rare word can split finer), so
/// settled usage, not this estimate, is what an app pays.
pub fn text_tokens<'a>(texts: impl IntoIterator<Item = &'a str>) -> i64 {
    #[derive(PartialEq, Clone, Copy)]
    enum Run {
        Letters,
        Digits,
        Spaces,
        Other,
    }
    fn close(run: Option<Run>, len: usize) -> usize {
        match run {
            Some(Run::Letters) => len.div_ceil(4),
            Some(Run::Digits) => len.div_ceil(3),
            Some(Run::Spaces) => (len - 1).div_ceil(4),
            Some(Run::Other) | None => 0,
        }
    }
    let mut total = 0usize;
    for text in texts {
        let (mut run, mut len) = (None, 0usize);
        for b in text.bytes() {
            let class = if b.is_ascii_alphabetic() {
                Run::Letters
            } else if b.is_ascii_digit() {
                Run::Digits
            } else if b == b' ' {
                Run::Spaces
            } else {
                Run::Other
            };
            if class == Run::Other {
                total = total.saturating_add(close(run, len)).saturating_add(1);
                (run, len) = (None, 0);
            } else if run == Some(class) {
                len += 1;
            } else {
                total = total.saturating_add(close(run, len));
                (run, len) = (Some(class), 1);
            }
        }
        total = total.saturating_add(close(run, len));
    }
    i64::try_from(total).unwrap_or(i64::MAX)
}

/// Tokens for a chat request: each message's text and overhead, plus the reply priming.
pub fn chat_tokens<'a>(messages: impl IntoIterator<Item = &'a str>) -> i64 {
    messages
        .into_iter()
        .map(|m| text_tokens([m]).saturating_add(TOKENS_PER_MESSAGE))
        .fold(TOKENS_PER_REPLY, i64::saturating_add)
}

/// The most input tokens a text can bill: byte-level BPE never yields more tokens than the text
/// has bytes (tiktoken README). Holds a call that ends without reported usage.
pub fn text_bound<'a>(texts: impl IntoIterator<Item = &'a str>) -> i64 {
    texts
        .into_iter()
        .map(|t| i64::try_from(t.len()).unwrap_or(i64::MAX))
        .fold(0, i64::saturating_add)
}

/// Shared input token counter for chat requests with optional tools, tool calls, tool results,
/// thought signatures, and named `tool_choice`. `measure` is `text_tokens` (reservation estimate)
/// or `text_bound` (conservative unresolved byte upper bound).
fn count_chat_input(
    system: Option<&str>,
    messages: &[Message],
    tools: &[ToolDefinition],
    tool_choice: Option<&ToolChoice>,
    measure: fn(&str) -> i64,
) -> i64 {
    let mut id_to_name: HashMap<&str, &str> = HashMap::new();
    let mut total = messages
        .iter()
        .map(|m| m.content.as_str())
        .chain(system)
        .map(|s| measure(s).saturating_add(TOKENS_PER_MESSAGE))
        .fold(TOKENS_PER_REPLY, i64::saturating_add);
    for m in messages {
        for tc in &m.tool_calls {
            id_to_name.insert(tc.id.as_str(), tc.name.as_str());
            total = total
                .saturating_add(measure(&tc.id))
                .saturating_add(measure(&tc.name))
                .saturating_add(measure(&tc.arguments))
                .saturating_add(tc.thought_signature.as_deref().map_or(0, measure))
                .saturating_add(TOKENS_PER_MESSAGE);
        }
        if let Some(id) = &m.tool_call_id {
            total = total
                .saturating_add(measure(id))
                .saturating_add(TOKENS_PER_MESSAGE);
            let resolved_name = m
                .tool_name
                .as_deref()
                .or_else(|| id_to_name.get(id.as_str()).copied());
            if let Some(name) = resolved_name {
                total = total.saturating_add(measure(name));
            }
        }
    }
    for t in tools {
        let params = t.parameters.to_string();
        total = total
            .saturating_add(measure(&t.name))
            .saturating_add(t.description.as_deref().map_or(0, measure))
            .saturating_add(measure(&params))
            .saturating_add(TOKENS_PER_MESSAGE);
    }
    if let Some(choice) = tool_choice {
        total = total.saturating_add(TOKENS_PER_MESSAGE);
        if let ToolChoice::Named { name } = choice {
            total = total.saturating_add(measure(name));
        }
    }
    total
}

fn response_format_tokens<F: Fn(&str) -> i64>(fmt: Option<&ResponseFormat>, measure: F) -> i64 {
    let Some(fmt) = fmt else {
        return 0;
    };
    let wire = match fmt {
        ResponseFormat::JsonObject => serde_json::json!({ "type": "json_object" }).to_string(),
        ResponseFormat::JsonSchema(rs) => {
            let mut spec = serde_json::json!({
                "name": rs.name,
                "schema": rs.schema,
                "strict": rs.strict,
            });
            if let Some(desc) = &rs.description {
                spec["description"] = serde_json::json!(desc);
            }
            serde_json::json!({
                "type": "json_schema",
                "json_schema": spec,
            })
            .to_string()
        }
    };
    measure(&wire).saturating_add(TOKENS_PER_MESSAGE)
}

/// Estimated input tokens for a chat request including system, messages, tool definitions,
/// assistant tool calls, tool results (including resolved function names), `tool_choice`, and
/// any `response_format` schema.
pub fn chat_input_tokens(
    system: Option<&str>,
    messages: &[Message],
    tools: &[ToolDefinition],
    tool_choice: Option<&ToolChoice>,
    response_format: Option<&ResponseFormat>,
) -> i64 {
    count_chat_input(system, messages, tools, tool_choice, |s| text_tokens([s]))
        .saturating_add(response_format_tokens(response_format, |s| text_tokens([s])))
}

/// `text_bound` for a chat request as sent: each message (the system instruction is one) with
/// its overhead, assistant tool calls, tool results (with repeated function names), serialized
/// tool definitions, named `tool_choice`, reply priming and any structured output schema.
pub fn request_input_bound(req: &GenerateRequest) -> i64 {
    let total = count_chat_input(
        req.system.as_deref(),
        &req.messages,
        &req.tools,
        req.tool_choice.as_ref(),
        |s| text_bound([s]),
    );
    let schema = response_format_tokens(req.response_format.as_ref(), |s| text_bound([s]));
    total.saturating_add(schema)
}

pub fn estimate_tokens(input_tokens: i64, max_tokens: u32) -> i64 {
    input_tokens.saturating_add(i64::from(max_tokens))
}

/// Worst-case reservation and unresolved-hold price: prices input at the highest configured input
/// rate (standard, cache read, or cache write) and output at the highest configured output rate
/// (standard or reasoning), rounded up to whole microdollars.
pub fn reservation_cost_micros(p: &Pricing, input: i64, output: i64) -> i64 {
    let input_rate = p
        .input_micros_per_mtok
        .max(p.cache_write_micros_per_mtok.unwrap_or(0))
        .max(p.cache_read_micros_per_mtok.unwrap_or(0));
    let output_rate = p
        .output_micros_per_mtok
        .max(p.reasoning_micros_per_mtok.unwrap_or(0));
    let micros = i128::from(input.max(0)) * i128::from(input_rate)
        + i128::from(output.max(0)) * i128::from(output_rate);
    i64::try_from((micros + 999_999) / 1_000_000).unwrap_or(i64::MAX)
}

/// Settled price using provider-reported cache-read, cache-write, and reasoning token subsets.
/// Invalid provider breakdowns that exceed total input or output are clamped (preferring the
/// cache-write bucket first) so a malformed report can never produce negative tokens.
pub fn settled_cost_micros(p: &Pricing, input: i64, output: i64, breakdown: TokenBreakdown) -> i64 {
    let input = input.max(0);
    let output = output.max(0);
    let clamped = breakdown.clamp_to_totals(input, output);
    let cache_write = clamped.cache_write.unwrap_or(0);
    let cache_read = clamped.cache_read.unwrap_or(0);
    let uncached_input = input - cache_write - cache_read;
    let reasoning = clamped.reasoning.unwrap_or(0);
    let standard_output = output - reasoning;

    let r_in = i128::from(p.input_micros_per_mtok);
    let r_out = i128::from(p.output_micros_per_mtok);
    let r_cache_read = i128::from(p.cache_read_micros_per_mtok.unwrap_or(p.input_micros_per_mtok));
    let r_cache_write = i128::from(p.cache_write_micros_per_mtok.unwrap_or(p.input_micros_per_mtok));
    let r_reasoning = i128::from(p.reasoning_micros_per_mtok.unwrap_or(p.output_micros_per_mtok));

    let micros = i128::from(uncached_input) * r_in
        + i128::from(cache_read) * r_cache_read
        + i128::from(cache_write) * r_cache_write
        + i128::from(standard_output) * r_out
        + i128::from(reasoning) * r_reasoning;
    i64::try_from((micros + 999_999) / 1_000_000).unwrap_or(i64::MAX)
}

pub fn cost_micros(p: &Pricing, input: i64, output: i64) -> i64 {
    settled_cost_micros(p, input, output, TokenBreakdown::default())
}

#[cfg(test)]
mod tests {
    use super::{
        Pricing, TokenBreakdown, chat_tokens, cost_micros, reservation_cost_micros, settled_cost_micros,
        text_tokens,
    };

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
        use crate::model::{GenerateRequest, Message, Role, ToolCall, ToolChoice, ToolDefinition};
        use serde_json::json;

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
            named_bound >= base_bound + "get_weather".len() as i64 + super::TOKENS_PER_MESSAGE,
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
            par_bound >= named_bound + 2 * ("get_weather".len() as i64) + "sig1".len() as i64,
            "parallel tool results and thought signature must be counted in bound"
        );
        let base_bound_before = super::request_input_bound(&parallel_req);
        let with_json_obj = GenerateRequest {
            response_format: Some(crate::model::ResponseFormat::JsonObject),
            ..parallel_req
        };
        let delta = super::request_input_bound(&with_json_obj) - base_bound_before;
        assert!(
            delta >= r#"{"type":"json_object"}"#.len() as i64,
            "unresolved bound must cover serialized json_object overhead (delta={delta})"
        );
    }
}
