use std::collections::HashMap;

use aws_sdk_bedrockruntime::types::{ContentBlockDelta, ContentBlockStart, ConverseStreamOutput};

use super::super::{Native, ProviderError, ProviderEvent, ToolCallDelta};

/// Stop reasons that end a Bedrock Converse stream normally.
pub(super) const NORMAL_STOP: &[&str] = &[
    "end_turn",
    "tool_use",
    "max_tokens",
    "stop_sequence",
    "guardrail_intervened",
    "content_filtered",
    "model_context_window_exceeded",
];

pub(super) struct StreamState {
    max_bytes: usize,
    bytes: usize,
    finished: bool,
    /// Maps Bedrock `content_block_index` -> `(tool_index, saw_args_delta)`.
    block_to_tool: HashMap<i32, (usize, bool)>,
    next_tool: usize,
}

fn tool_delta(
    index: usize,
    id: Option<String>,
    name: Option<String>,
    arguments_delta: String,
) -> ProviderEvent {
    ProviderEvent::ToolCallDelta(ToolCallDelta {
        index,
        id,
        name,
        arguments_delta,
        thought_signature: None,
    })
}

impl StreamState {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            bytes: 0,
            finished: false,
            block_to_tool: HashMap::new(),
            next_tool: 0,
        }
    }

    fn count_bytes(&mut self, len: usize) -> Result<(), ProviderError> {
        self.bytes = self.bytes.saturating_add(len);
        if self.bytes > self.max_bytes {
            return Err(ProviderError::ambiguous("provider response exceeded size cap"));
        }
        Ok(())
    }

    pub(super) fn on_event(
        &mut self,
        output: ConverseStreamOutput,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        match output {
            ConverseStreamOutput::ContentBlockStart(s) => {
                if let Some(ContentBlockStart::ToolUse(tu)) = s.start {
                    let idx = self.next_tool;
                    if idx >= super::super::tools::MAX_TOOLS {
                        return Err(ProviderError::ambiguous("provider emitted too many tool calls"));
                    }
                    self.count_bytes(tu.name.len().saturating_add(tu.tool_use_id.len()))?;
                    self.next_tool = self.next_tool.saturating_add(1);
                    self.block_to_tool.insert(s.content_block_index, (idx, false));
                    return Ok(vec![tool_delta(
                        idx,
                        Some(tu.tool_use_id),
                        Some(tu.name),
                        String::new(),
                    )]);
                }
                Ok(Vec::new())
            }
            ConverseStreamOutput::ContentBlockDelta(d) => match d.delta {
                Some(ContentBlockDelta::Text(t)) => {
                    self.count_bytes(t.len())?;
                    Ok(vec![ProviderEvent::Delta(t)])
                }
                Some(ContentBlockDelta::ToolUse(tu)) => {
                    self.count_bytes(tu.input.len())?;
                    if !tu.input.is_empty()
                        && let Some((idx, saw_args)) = self.block_to_tool.get_mut(&d.content_block_index)
                    {
                        *saw_args = true;
                        return Ok(vec![tool_delta(*idx, None, None, tu.input)]);
                    }
                    Ok(Vec::new())
                }
                _ => Ok(Vec::new()),
            },
            ConverseStreamOutput::ContentBlockStop(s) => {
                if let Some((idx, false)) = self.block_to_tool.remove(&s.content_block_index) {
                    // Zero-argument Bedrock tool calls emit no ToolUse delta; emit valid `{}`.
                    return Ok(vec![tool_delta(idx, None, None, "{}".to_owned())]);
                }
                Ok(Vec::new())
            }
            ConverseStreamOutput::MessageStop(m) => {
                let reason = m.stop_reason.as_str();
                if !NORMAL_STOP.contains(&reason) {
                    return Err(ProviderError::ambiguous("provider finished with an error"));
                }
                self.finished = true;
                Ok(Native::finish(reason)
                    .map(ProviderEvent::Native)
                    .into_iter()
                    .collect())
            }
            ConverseStreamOutput::Metadata(m) => {
                let Some(u) = m.usage else {
                    return Ok(Vec::new());
                };
                let non_neg = |v: Option<i32>| v.filter(|v| *v >= 0).map(i64::from);
                let ev = ProviderEvent::Usage {
                    input: i64::from(u.input_tokens)
                        .max(0)
                        .saturating_add(non_neg(u.cache_read_input_tokens).unwrap_or(0))
                        .saturating_add(non_neg(u.cache_write_input_tokens).unwrap_or(0)),
                    output: i64::from(u.output_tokens).max(0),
                };
                let mut native = Native::default();
                for (k, v) in [
                    ("cacheReadInputTokens", u.cache_read_input_tokens),
                    ("cacheWriteInputTokens", u.cache_write_input_tokens),
                ] {
                    if let Some(v) = non_neg(v) {
                        native.usage.insert(k, v);
                    }
                }
                if native.usage.is_empty() {
                    Ok(vec![ev])
                } else {
                    Ok(vec![ProviderEvent::Native(native), ev])
                }
            }
            _ => Ok(Vec::new()),
        }
    }

    pub(super) fn on_end(&self) -> Result<ProviderEvent, ProviderError> {
        if self.finished {
            Ok(ProviderEvent::Done)
        } else {
            Err(ProviderError::ambiguous("provider stream ended before stop"))
        }
    }
}
