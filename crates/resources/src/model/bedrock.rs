//! Amazon Bedrock adapter: ConverseStream for generation, InvokeModel for Titan Text
//! Embeddings V2. SDK retries are disabled and timeouts are explicit. Credentials come from the
//! default chain (the EC2 instance role). Only request construction is exercised in tests.

use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use aws_sdk_bedrockruntime::{
    Client,
    config::{BehaviorVersion, Region, retry::RetryConfig, timeout::TimeoutConfig},
    error::SdkError,
    operation::converse_stream::builders::ConverseStreamFluentBuilder,
    primitives::Blob,
    types::{
        AnyToolChoice, AutoToolChoice, ContentBlock, ContentBlockDelta, ContentBlockStart, ConversationRole,
        ConverseStreamOutput, InferenceConfiguration, Message as BrMessage, SpecificToolChoice,
        SystemContentBlock, Tool, ToolChoice as BrToolChoice, ToolConfiguration, ToolInputSchema,
        ToolResultBlock, ToolResultContentBlock, ToolSpecification, ToolUseBlock,
    },
};
use aws_smithy_types::{Document, Number};
use serde_json::{Value, json};

use super::{
    EmbedRequest, EmbedResult, EventStream, GenerateRequest, Native, ProviderError, ProviderEvent, Role,
    ToolCallDelta, ToolChoice, tools::parse_arguments_object,
};

fn json_to_document(v: &Value) -> Result<Document, ProviderError> {
    match v {
        Value::Null => Ok(Document::Null),
        Value::Bool(b) => Ok(Document::Bool(*b)),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Ok(Document::Number(Number::PosInt(u)))
            } else if let Some(i) = n.as_i64() {
                Ok(Document::Number(Number::NegInt(i)))
            } else if let Some(f) = n.as_f64().filter(|f| f.is_finite())
                && !super::tools::has_lossy_json_number(&n.to_string())
            {
                Ok(Document::Number(Number::Float(f)))
            } else {
                Err(ProviderError::not_sent(
                    "bedrock document contains unrepresentable number",
                ))
            }
        }
        Value::String(s) => Ok(Document::String(s.clone())),
        Value::Array(arr) => arr
            .iter()
            .map(json_to_document)
            .collect::<Result<Vec<_>, _>>()
            .map(Document::Array),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| Ok((k.clone(), json_to_document(v)?)))
            .collect::<Result<HashMap<_, _>, _>>()
            .map(Document::Object),
    }
}

/// Stop reasons that end a Bedrock Converse stream normally.
const NORMAL_STOP: &[&str] = &[
    "end_turn",
    "tool_use",
    "max_tokens",
    "stop_sequence",
    "guardrail_intervened",
    "content_filtered",
    "model_context_window_exceeded",
];

struct StreamState {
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
    fn new(max_bytes: usize) -> Self {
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

    fn on_event(&mut self, output: ConverseStreamOutput) -> Result<Vec<ProviderEvent>, ProviderError> {
        match output {
            ConverseStreamOutput::ContentBlockStart(s) => {
                if let Some(ContentBlockStart::ToolUse(tu)) = s.start {
                    let idx = self.next_tool;
                    if idx >= super::tools::MAX_TOOLS {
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

    fn on_end(&self) -> Result<ProviderEvent, ProviderError> {
        if self.finished {
            Ok(ProviderEvent::Done)
        } else {
            Err(ProviderError::ambiguous("provider stream ended before stop"))
        }
    }
}

pub struct Bedrock {
    client: Client,
}

fn timeouts(timeout: Duration) -> TimeoutConfig {
    TimeoutConfig::builder()
        .connect_timeout(Duration::from_secs(5).min(timeout))
        .read_timeout(timeout)
        .operation_attempt_timeout(timeout)
        .build()
}

/// Client configuration with retries disabled. Shared by the runtime path and the unit test.
pub fn client_config(
    base: aws_sdk_bedrockruntime::config::Builder,
    region: String,
    timeout: Duration,
) -> aws_sdk_bedrockruntime::Config {
    base.behavior_version(BehaviorVersion::latest())
        .region(Region::new(region))
        .retry_config(RetryConfig::disabled())
        .timeout_config(timeouts(timeout))
        .build()
}

fn classify<E, R>(e: SdkError<E, R>) -> ProviderError {
    match e {
        // The request was never built, so nothing was sent.
        SdkError::ConstructionFailure(_) => ProviderError::not_sent("bedrock request construction failed"),
        SdkError::TimeoutError(_) => ProviderError::ambiguous("bedrock timed out"),
        SdkError::DispatchFailure(_) => ProviderError::ambiguous("bedrock dispatch failed"),
        SdkError::ResponseError(_) => ProviderError::ambiguous("bedrock response unreadable"),
        SdkError::ServiceError(_) => ProviderError::ambiguous("bedrock service error"),
        _ => ProviderError::ambiguous("bedrock request failed"),
    }
}

impl Bedrock {
    pub async fn new(region: String, timeout: Duration) -> Self {
        let shared = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(region.clone()))
            .retry_config(RetryConfig::disabled())
            .timeout_config(timeouts(timeout))
            .load()
            .await;
        let conf = client_config(
            aws_sdk_bedrockruntime::config::Builder::from(&shared),
            region,
            timeout,
        );
        Self {
            client: Client::from_conf(conf),
        }
    }

    pub fn converse_request(
        client: &Client,
        req: &GenerateRequest,
    ) -> Result<ConverseStreamFluentBuilder, ProviderError> {
        let mut messages: Vec<BrMessage> = Vec::with_capacity(req.messages.len());
        let mut pending_results: Vec<ContentBlock> = Vec::new();
        let flush_results = |messages: &mut Vec<BrMessage>, pending: &mut Vec<ContentBlock>| {
            if !pending.is_empty()
                && let Ok(msg) = BrMessage::builder()
                    .role(ConversationRole::User)
                    .set_content(Some(std::mem::take(pending)))
                    .build()
            {
                messages.push(msg);
            }
        };
        for m in &req.messages {
            match m.role {
                Role::Tool => {
                    if let Ok(tr) = ToolResultBlock::builder()
                        .tool_use_id(m.tool_call_id.as_deref().unwrap_or_default())
                        .content(ToolResultContentBlock::Text(m.content.clone()))
                        .build()
                    {
                        pending_results.push(ContentBlock::ToolResult(tr));
                    }
                }
                Role::User => {
                    flush_results(&mut messages, &mut pending_results);
                    if let Ok(msg) = BrMessage::builder()
                        .role(ConversationRole::User)
                        .content(ContentBlock::Text(m.content.clone()))
                        .build()
                    {
                        messages.push(msg);
                    }
                }
                Role::Assistant => {
                    flush_results(&mut messages, &mut pending_results);
                    let mut blocks = Vec::new();
                    if !m.content.is_empty() || m.tool_calls.is_empty() {
                        blocks.push(ContentBlock::Text(m.content.clone()));
                    }
                    for tc in &m.tool_calls {
                        let parsed = parse_arguments_object(&tc.arguments)?;
                        let input = json_to_document(&Value::Object(parsed))?;
                        if let Ok(tu) = ToolUseBlock::builder()
                            .tool_use_id(&tc.id)
                            .name(&tc.name)
                            .input(input)
                            .build()
                        {
                            blocks.push(ContentBlock::ToolUse(tu));
                        }
                    }
                    if let Ok(msg) = BrMessage::builder()
                        .role(ConversationRole::Assistant)
                        .set_content(Some(blocks))
                        .build()
                    {
                        messages.push(msg);
                    }
                }
            }
        }
        flush_results(&mut messages, &mut pending_results);
        let max_tokens = i32::try_from(req.max_tokens).unwrap_or(i32::MAX);
        let mut b = client
            .converse_stream()
            .model_id(&req.model)
            .set_messages(Some(messages))
            .inference_config(InferenceConfiguration::builder().max_tokens(max_tokens).build());
        if let Some(s) = &req.system {
            b = b.system(SystemContentBlock::Text(s.clone()));
        }
        let has_tool_history = req
            .messages
            .iter()
            .any(|m| m.role == Role::Tool || !m.tool_calls.is_empty());
        let skip_tools = matches!(req.tool_choice, Some(ToolChoice::None)) && !has_tool_history;
        if !req.tools.is_empty() && !skip_tools {
            let mut tc_builder = ToolConfiguration::builder();
            for t in &req.tools {
                let schema_doc = json_to_document(&t.parameters)?;
                let mut spec = ToolSpecification::builder()
                    .name(&t.name)
                    .input_schema(ToolInputSchema::Json(schema_doc));
                if let Some(desc) = &t.description {
                    spec = spec.description(desc);
                }
                if let Ok(built) = spec.build() {
                    tc_builder = tc_builder.tools(Tool::ToolSpec(built));
                }
            }
            if let Some(choice) = &req.tool_choice {
                match choice {
                    ToolChoice::Auto | ToolChoice::None => {
                        tc_builder =
                            tc_builder.tool_choice(BrToolChoice::Auto(AutoToolChoice::builder().build()));
                    }
                    ToolChoice::Required => {
                        tc_builder =
                            tc_builder.tool_choice(BrToolChoice::Any(AnyToolChoice::builder().build()));
                    }
                    ToolChoice::Named { name } => {
                        if let Ok(spec) = SpecificToolChoice::builder().name(name).build() {
                            tc_builder = tc_builder.tool_choice(BrToolChoice::Tool(spec));
                        }
                    }
                }
            }
            if let Ok(cfg) = tc_builder.build() {
                b = b.tool_config(cfg);
            }
        }
        Ok(b)
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        let out = Self::converse_request(&self.client, &req)?
            .send()
            .await
            .map_err(classify)?;
        let start = (
            Some(out.stream),
            VecDeque::<ProviderEvent>::new(),
            StreamState::new(super::sse::stream_cap(req.max_tokens)),
        );
        let stream = futures::stream::unfold(start, |(rx, mut pending, mut state)| async move {
            if let Some(ev) = pending.pop_front() {
                return Some((Ok(ev), (rx, pending, state)));
            }
            let mut rx = rx?;
            loop {
                match rx.recv().await {
                    Ok(Some(output)) => match state.on_event(output) {
                        Ok(evs) => {
                            pending.extend(evs);
                            if let Some(ev) = pending.pop_front() {
                                return Some((Ok(ev), (Some(rx), pending, state)));
                            }
                        }
                        Err(e) => return Some((Err(e), (None, VecDeque::new(), state))),
                    },
                    // Metadata (usage) follows MessageStop, so `finished` is already true here.
                    Ok(None) => return Some((state.on_end(), (None, VecDeque::new(), state))),
                    Err(e) => return Some((Err(classify(e)), (None, VecDeque::new(), state))),
                }
            }
        });
        Ok(Box::pin(stream))
    }

    /// Titan Text Embeddings V2 takes one input per call. Any failure after the first call is
    /// ambiguous for the whole request.
    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        let mut vectors = Vec::with_capacity(req.inputs.len());
        let mut tokens = 0i64;
        for input in &req.inputs {
            let body = json!({ "inputText": input, "dimensions": req.dimensions, "normalize": true });
            let out = self
                .client
                .invoke_model()
                .model_id(&req.model)
                .content_type("application/json")
                .accept("application/json")
                .body(Blob::new(body.to_string()))
                .send()
                .await
                .map_err(|e| {
                    let first = vectors.is_empty();
                    let err = classify(e);
                    ProviderError {
                        no_charge_proof: first && err.no_charge_proof,
                    }
                })?;
            let (vec, item_tokens) = parse_embed_item(out.body().as_ref(), req.dimensions)?;
            tokens = accumulate_embed_tokens(tokens, item_tokens)?;
            vectors.push(vec);
        }
        Ok(EmbedResult {
            vectors,
            input_tokens: tokens,
            native: Native::default(),
        })
    }
}

fn parse_embed_item(body: &[u8], expected_dims: u32) -> Result<(Vec<f32>, i64), ProviderError> {
    if body.len() > super::embed_cap(1, expected_dims) {
        return Err(ProviderError::ambiguous("provider response too large"));
    }
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| ProviderError::ambiguous("invalid bedrock embedding body"))?;
    let vec: Vec<f32> = serde_json::from_value(v["embedding"].clone())
        .map_err(|_| ProviderError::ambiguous("invalid bedrock embedding"))?;
    if vec.len() != expected_dims as usize || !vec.iter().all(|v| v.is_finite()) {
        return Err(ProviderError::ambiguous("provider embed shape mismatch"));
    }
    let count = v["inputTextTokenCount"]
        .as_i64()
        .filter(|t| *t >= 0)
        .ok_or_else(|| ProviderError::ambiguous("embedding without valid token count"))?;
    Ok((vec, count))
}

fn accumulate_embed_tokens(total: i64, item: i64) -> Result<i64, ProviderError> {
    if item < 0 {
        return Err(ProviderError::ambiguous("negative embedding token count"));
    }
    total
        .checked_add(item)
        .ok_or_else(|| ProviderError::ambiguous("embedding token count overflow"))
}

#[cfg(test)]
#[path = "bedrock_tests.rs"]
mod tests;
