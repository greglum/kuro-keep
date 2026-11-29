use std::collections::HashMap;

use serde_json::Value;

use super::super::{
    Native, ProviderError, ProviderEvent, ToolCallDelta,
    sse::{self, Dialect, Item},
};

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
pub(super) struct Events {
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
                if tool_idx >= super::super::tools::MAX_TOOLS {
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
