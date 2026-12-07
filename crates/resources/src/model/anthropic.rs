//! Anthropic Messages adapter: `POST {base}/v1/messages` with `stream: true` (SSE), the key in
//! the connection's header (`x-api-key` by the `anthropic` preset) and `anthropic-version` from
//! the connection's `api_version`, which is stored on save (`DEFAULT_VERSION` when none is set). The system prompt is the top-level `system` field. Generate
//! only: Anthropic has no embeddings API.
//!
//! Events: `message_start` carries `usage.input_tokens`, `content_block_delta` with a `text_delta`
//! carries text, `message_delta` carries the stop reason and cumulative `usage.output_tokens`
//! (and sometimes `input_tokens`, which then wins), `message_stop` ends the stream, and `error`
//! is a failure after the request arrived. `ping`, block start and stop, and event types this
//! adapter does not know are ignored. Usage is sent only at `message_stop`, and only when both
//! counts arrived. Charge evidence follows `openai.rs`: only connect or build failures are
//! `not_sent`.

use serde_json::{Value, json};

use super::{
    AuthHeader, EventStream, GenerateRequest, HttpWire, ProviderError, Role, ToolChoice, auth,
    cache::control_json, sse, tools::parse_arguments_object,
};
#[cfg(test)]
use super::{
    Native, ProviderEvent, ToolCallDelta,
    sse::{Dialect, Item},
};
use events::Events;

mod events;

/// Stored on save when an Anthropic connection sets no `api_version` (`Settings::normalize`).
pub const DEFAULT_VERSION: &str = "2023-06-01";

pub struct Anthropic {
    base: String,
    version: Option<String>,
    auth: Option<AuthHeader>,
    http: reqwest::Client,
}

impl Anthropic {
    pub fn new(w: &HttpWire, auth: Option<AuthHeader>, http: reqwest::Client) -> Self {
        Self {
            base: w.base_url.trim_end_matches('/').to_owned(),
            version: w.api_version.clone(),
            auth,
            http,
        }
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        let url = format!("{}/v1/messages", self.base);
        let payload = body(&req)?;
        let mut builder = auth::post(&self.http, &url, self.auth.as_ref(), &payload)?;
        builder = auth::with_trace(builder, req.trace.as_ref());
        if let Some(v) = &self.version {
            builder = builder.header("anthropic-version", v);
        }
        let resp = auth::send(builder).await?;
        Ok(sse::events_with(
            resp,
            sse::stream_cap(req.max_tokens),
            Events::default(),
        ))
    }
}

fn anthropic_messages(req: &GenerateRequest) -> Result<Vec<Value>, ProviderError> {
    let mut out: Vec<Value> = Vec::with_capacity(req.messages.len());
    let mut pending_results: Vec<Value> = Vec::new();
    let flush_results = |out: &mut Vec<Value>, pending: &mut Vec<Value>| {
        if !pending.is_empty() {
            out.push(json!({ "role": "user", "content": std::mem::take(pending) }));
        }
    };
    for (i, m) in req.messages.iter().enumerate() {
        // A breakpoint marks the last block sent for this message. Anthropic refuses one on
        // empty text, so an empty message keeps none.
        let cached = req.cache.message(i);
        match m.role {
            Role::Tool => {
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id.as_deref().unwrap_or_default(),
                    "content": m.content,
                });
                if cached {
                    block["cache_control"] = control_json();
                }
                pending_results.push(block);
            }
            Role::User => {
                flush_results(&mut out, &mut pending_results);
                out.push(json!({ "role": "user", "content": text_content(&m.content, cached) }));
            }
            Role::Assistant => {
                flush_results(&mut out, &mut pending_results);
                if m.tool_calls.is_empty() {
                    out.push(json!({ "role": "assistant", "content": text_content(&m.content, cached) }));
                } else {
                    let mut blocks = Vec::new();
                    if !m.content.is_empty() {
                        blocks.push(json!({ "type": "text", "text": m.content }));
                    }
                    for tc in &m.tool_calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": tc.name,
                            "input": Value::Object(parse_arguments_object(&tc.arguments)?),
                        }));
                    }
                    if cached && let Some(last) = blocks.last_mut() {
                        last["cache_control"] = control_json();
                    }
                    out.push(json!({ "role": "assistant", "content": blocks }));
                }
            }
        }
    }
    flush_results(&mut out, &mut pending_results);
    Ok(out)
}

/// Plain string content, or one text block with a breakpoint when `cached` and not empty.
fn text_content(text: &str, cached: bool) -> Value {
    if cached && !text.is_empty() {
        json!([{ "type": "text", "text": text, "cache_control": control_json() }])
    } else {
        json!(text)
    }
}

pub(crate) fn body(req: &GenerateRequest) -> Result<Value, ProviderError> {
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "messages": anthropic_messages(req)?,
        "stream": true,
    });
    if let Some(system) = &req.system {
        body["system"] = if req.cache.system.is_empty() {
            json!(system)
        } else {
            let blocks: Vec<Value> = req
                .cache
                .system_blocks(system)
                .into_iter()
                .map(|(text, cached)| {
                    let mut b = json!({ "type": "text", "text": text });
                    if cached {
                        b["cache_control"] = control_json();
                    }
                    b
                })
                .collect();
            Value::Array(blocks)
        };
    }
    // Admission checked the option against the resource's flags and `budget_tokens < max_tokens`.
    if let Some(thinking) = req
        .provider_options
        .as_ref()
        .and_then(|o| o.anthropic.as_ref())
        .and_then(|o| o.thinking)
    {
        body["thinking"] = json!(thinking);
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut obj = json!({
                    "name": t.name,
                    "input_schema": t.parameters,
                });
                if let Some(desc) = &t.description {
                    obj["description"] = json!(desc);
                }
                if req.cache.tool(i) {
                    obj["cache_control"] = control_json();
                }
                obj
            })
            .collect();
        body["tools"] = Value::Array(tools);
        let disable_parallel = req.parallel_tool_calls == Some(false);
        let mut choice_val = match &req.tool_choice {
            Some(ToolChoice::Auto) => Some(json!({ "type": "auto" })),
            Some(ToolChoice::None) => Some(json!({ "type": "none" })),
            Some(ToolChoice::Required) => Some(json!({ "type": "any" })),
            Some(ToolChoice::Named { name }) => Some(json!({ "type": "tool", "name": name })),
            None if disable_parallel => Some(json!({ "type": "auto" })),
            None => None,
        };
        if disable_parallel
            && !matches!(req.tool_choice, Some(ToolChoice::None))
            && let Some(ref mut obj) = choice_val
        {
            obj["disable_parallel_tool_use"] = json!(true);
        }
        if let Some(val) = choice_val {
            body["tool_choice"] = val;
        }
    }
    super::sampling::apply_flat(&mut body, &req.sampling, "temperature", "top_p", "stop_sequences");
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lines: &[&str]) -> Vec<Item> {
        let mut d = Events::default();
        lines.iter().flat_map(|l| d.line(l.as_bytes())).collect()
    }

    #[test]
    fn maps_text_usage_and_stop() {
        let out = run(&[
            "event: message_start",
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":25,"output_tokens":1,"cache_read_input_tokens":0}}}"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"data: {"type":"ping"}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"x"}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":15,"output_tokens_details":{"thinking_tokens":4}}}"#,
            r#"data: {"type":"message_stop"}"#,
        ]);
        let ok: Vec<_> = out.into_iter().map(|r| r.expect("ok")).collect();
        assert_eq!(
            ok,
            vec![
                Native::event(None, &[("cache_read_input_tokens", 0)]),
                ProviderEvent::Delta("Hi".into()),
                Native::event(Some("refusal"), &[]),
                Native::event(None, &[("output_tokens_details.thinking_tokens", 4)]),
                ProviderEvent::Usage {
                    input: 25,
                    output: 15
                },
                ProviderEvent::Done,
            ]
        );
        // Without output usage, the stream still ends but carries no usage.
        let out = run(&[r#"data: {"type":"message_stop"}"#]);
        assert!(matches!(out.as_slice(), [Ok(ProviderEvent::Done)]));
    }

    #[test]
    fn errors_and_unknown_stops_are_ambiguous() {
        for line in [
            r#"data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"something_new"},"usage":{"output_tokens":1}}"#,
            "data: {not json",
        ] {
            let out = run(&[line]);
            let err = out.iter().find_map(|r| r.as_ref().err()).expect(line);
            assert!(!err.no_charge_proof, "{line}");
        }
    }

    #[test]
    fn message_delta_input_tokens_without_cache_fields_preserves_message_start_cache_counts() {
        let out = run(&[
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":100,"cache_creation_input_tokens":200,"cache_read_input_tokens":500,"output_tokens":1}}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":100,"output_tokens":50}}"#,
            r#"data: {"type":"message_stop"}"#,
        ]);
        let usage = out.iter().find_map(|r| match r {
            Ok(ProviderEvent::Usage { input, output }) => Some((*input, *output)),
            _ => None,
        });
        assert_eq!(usage, Some((800, 50)));
    }

    #[test]
    fn maps_tool_use_request_and_input_json_delta_stream() {
        use crate::model::{Message, ToolCall, ToolDefinition};
        let req = GenerateRequest {
            model: "claude-sonnet-4".into(),
            system: None,
            messages: vec![
                Message::text(Role::User, "Weather?"),
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "toolu_1".into(),
                        name: "get_weather".into(),
                        arguments: "{\"city\":\"SEA\"}".into(),
                        thought_signature: None,
                    }],
                    tool_call_id: None,
                    tool_name: None,
                },
                Message {
                    role: Role::Tool,
                    content: "54F".into(),
                    tool_calls: Vec::new(),
                    tool_call_id: Some("toolu_1".into()),
                    tool_name: Some("get_weather".into()),
                },
            ],
            max_tokens: 64,
            request_hash: "h".into(),
            response_format: None,
            provider_options: None,
            tools: vec![ToolDefinition {
                name: "get_weather".into(),
                description: Some("Weather".into()),
                parameters: json!({"type":"object"}),
                strict: None,
            }],
            tool_choice: Some(ToolChoice::Required),
            parallel_tool_calls: Some(false),
            trace: None,
            cache: Default::default(),
            sampling: Default::default(),
        };
        let b = body(&req).expect("valid body");
        assert_eq!(b["tool_choice"]["type"], "any");
        assert_eq!(b["tool_choice"]["disable_parallel_tool_use"], true);
        assert_eq!(b["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(b["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(b["messages"][2]["content"][0]["tool_use_id"], "toolu_1");

        let out: Vec<_> = run(&[
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10}}}"#,
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_9","name":"get_weather","input":{}}}"#,
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"city\":\"SEA\"}"}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
            r#"data: {"type":"message_stop"}"#,
        ])
        .into_iter()
        .map(|r| r.expect("ok"))
        .collect();
        assert_eq!(
            out[0],
            ProviderEvent::ToolCallDelta(ToolCallDelta {
                index: 0,
                id: Some("toolu_9".into()),
                name: Some("get_weather".into()),
                arguments_delta: String::new(),
                thought_signature: None,
            })
        );
        assert_eq!(
            out[1],
            ProviderEvent::ToolCallDelta(ToolCallDelta {
                index: 0,
                id: None,
                name: None,
                arguments_delta: "{\"city\":\"SEA\"}".into(),
                thought_signature: None,
            })
        );
    }
}
