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

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{
    AuthHeader, EventStream, GenerateRequest, HttpWire, Native, ProviderError, ProviderEvent, Role,
    ToolCallDelta, ToolChoice, auth,
    sse::{self, Dialect, Item},
    tools::parse_arguments_object,
};

/// Stored on save when an Anthropic connection sets no `api_version` (`Settings::normalize`).
pub const DEFAULT_VERSION: &str = "2023-06-01";

/// Stop reasons that end a message normally. A refusal still ends with usage and is billed.
const NORMAL_STOP: &[&str] = &[
    "end_turn",
    "max_tokens",
    "stop_sequence",
    "tool_use",
    "pause_turn",
    "refusal",
    "model_context_window_exceeded",
];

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
    for m in &req.messages {
        match m.role {
            Role::Tool => {
                pending_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id.as_deref().unwrap_or_default(),
                    "content": m.content,
                }));
            }
            Role::User => {
                flush_results(&mut out, &mut pending_results);
                out.push(json!({ "role": "user", "content": m.content }));
            }
            Role::Assistant => {
                flush_results(&mut out, &mut pending_results);
                if m.tool_calls.is_empty() {
                    out.push(json!({ "role": "assistant", "content": m.content }));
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
                    out.push(json!({ "role": "assistant", "content": blocks }));
                }
            }
        }
    }
    flush_results(&mut out, &mut pending_results);
    Ok(out)
}

fn body(req: &GenerateRequest) -> Result<Value, ProviderError> {
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "messages": anthropic_messages(req)?,
        "stream": true,
    });
    if let Some(system) = &req.system {
        body["system"] = json!(system);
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
            .map(|t| {
                let mut obj = json!({
                    "name": t.name,
                    "input_schema": t.parameters,
                });
                if let Some(desc) = &t.description {
                    obj["description"] = json!(desc);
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
    Ok(body)
}

/// Anthropic usage details kept as native values.
fn native_usage(usage: &Value) -> Option<Item> {
    let paths = &[
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "output_tokens_details.thinking_tokens",
    ];
    Native::counts(usage, paths).map(|n| Ok(ProviderEvent::Native(n)))
}

#[derive(Default)]
struct Events {
    base_input: Option<i64>,
    cache_creation_input: i64,
    cache_read_input: i64,
    output: Option<i64>,
    /// Maps Anthropic `content_block` index -> `(tool_index, saw_args_delta)`.
    block_to_tool: HashMap<usize, (usize, bool)>,
    next_tool: usize,
}

impl Events {
    /// Update each input component only when present so a trailing `message_delta` that repeats
    /// `input_tokens` without cache counts never erases cache tokens reported in `message_start`.
    fn record_input(&mut self, usage: &Value) {
        if let Some(base) = sse::count(&usage["input_tokens"]) {
            self.base_input = Some(base);
        }
        if let Some(write) = sse::count(&usage["cache_creation_input_tokens"]) {
            self.cache_creation_input = write;
        }
        if let Some(read) = sse::count(&usage["cache_read_input_tokens"]) {
            self.cache_read_input = read;
        }
    }

    fn total_input(&self) -> Option<i64> {
        self.base_input.map(|base| {
            base.saturating_add(self.cache_creation_input)
                .saturating_add(self.cache_read_input)
        })
    }
}

impl Dialect for Events {
    fn line(&mut self, line: &[u8]) -> Vec<Item> {
        let v = match sse::data(line) {
            None => return Vec::new(),
            Some(Err(e)) => return vec![Err(e)],
            Some(Ok(v)) => v,
        };
        match v["type"].as_str().unwrap_or_default() {
            "message_start" => {
                let usage = &v["message"]["usage"];
                self.record_input(usage);
                native_usage(usage).into_iter().collect()
            }
            "content_block_start" if v["content_block"]["type"] == "tool_use" => {
                let block_idx = v["index"].as_u64().unwrap_or(0) as usize;
                let tool_idx = self.next_tool;
                if tool_idx >= super::tools::MAX_TOOLS {
                    return vec![Err(ProviderError::ambiguous(
                        "provider emitted too many tool calls",
                    ))];
                }
                self.next_tool = self.next_tool.saturating_add(1);
                self.block_to_tool.insert(block_idx, (tool_idx, false));
                let cb = &v["content_block"];
                vec![Ok(ProviderEvent::ToolCallDelta(ToolCallDelta {
                    index: tool_idx,
                    id: cb["id"].as_str().map(str::to_owned),
                    name: cb["name"].as_str().map(str::to_owned),
                    arguments_delta: String::new(),
                    thought_signature: None,
                }))]
            }
            "content_block_delta" if v["delta"]["type"] == "text_delta" => {
                match v["delta"]["text"].as_str() {
                    Some(t) if !t.is_empty() => vec![Ok(ProviderEvent::Delta(t.to_owned()))],
                    _ => Vec::new(),
                }
            }
            "content_block_delta" if v["delta"]["type"] == "input_json_delta" => {
                let block_idx = v["index"].as_u64().unwrap_or(0) as usize;
                match (
                    self.block_to_tool.get_mut(&block_idx),
                    v["delta"]["partial_json"].as_str(),
                ) {
                    (Some((tool_idx, saw_args)), Some(pj)) if !pj.is_empty() => {
                        *saw_args = true;
                        vec![Ok(ProviderEvent::ToolCallDelta(ToolCallDelta {
                            index: *tool_idx,
                            id: None,
                            name: None,
                            arguments_delta: pj.to_owned(),
                            thought_signature: None,
                        }))]
                    }
                    _ => Vec::new(),
                }
            }
            "content_block_stop" => {
                let block_idx = v["index"].as_u64().unwrap_or(0) as usize;
                if let Some((tool_idx, false)) = self.block_to_tool.remove(&block_idx) {
                    // Zero-argument Anthropic tool calls emit no input_json_delta; emit valid `{}`.
                    vec![Ok(ProviderEvent::ToolCallDelta(ToolCallDelta {
                        index: tool_idx,
                        id: None,
                        name: None,
                        arguments_delta: "{}".to_owned(),
                        thought_signature: None,
                    }))]
                } else {
                    Vec::new()
                }
            }
            "message_delta" => {
                let mut out = Vec::new();
                if let Some(reason) = v["delta"]["stop_reason"].as_str() {
                    if !NORMAL_STOP.contains(&reason) {
                        return vec![Err(ProviderError::ambiguous("provider finished with an error"))];
                    }
                    out.extend(Native::finish(reason).map(|n| Ok(ProviderEvent::Native(n))));
                }
                let usage = &v["usage"];
                out.extend(native_usage(usage));
                if let Some(out) = sse::count(&usage["output_tokens"]) {
                    self.output = Some(out);
                }
                self.record_input(usage);
                out
            }
            "message_stop" => {
                let mut out = Vec::new();
                if let (Some(input), Some(output)) = (self.total_input(), self.output) {
                    out.push(Ok(ProviderEvent::Usage { input, output }));
                }
                out.push(Ok(ProviderEvent::Done));
                out
            }
            "error" => vec![Err(ProviderError::ambiguous(
                "provider reported an error mid-stream",
            ))],
            _ => Vec::new(),
        }
    }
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
