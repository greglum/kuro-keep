//! Amazon Bedrock adapter: ConverseStream for generation, InvokeModel for Titan Text
//! Embeddings V2. SDK retries are disabled and timeouts are explicit. Credentials come from the
//! default chain (the EC2 instance role). Only request construction is exercised in tests.

use std::{collections::HashMap, time::Duration};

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
        // `next`: an event held back because one stream item became two.
        let start = (
            Some(out.stream),
            None::<ProviderEvent>,
            HashMap::<i32, usize>::new(),
            0usize,
        );
        let stream =
            futures::stream::unfold(start, |(rx, next, mut block_to_tool, mut next_tool)| async move {
                let mut rx = rx?;
                if let Some(ev) = next {
                    return Some((Ok(ev), (Some(rx), None, block_to_tool, next_tool)));
                }
                loop {
                    match rx.recv().await {
                        Ok(Some(ConverseStreamOutput::ContentBlockStart(s))) => {
                            if let Some(ContentBlockStart::ToolUse(tu)) = s.start {
                                let idx = next_tool;
                                if idx >= super::tools::MAX_TOOLS {
                                    return Some((
                                        Err(ProviderError::ambiguous("provider emitted too many tool calls")),
                                        (None, None, block_to_tool, next_tool),
                                    ));
                                }
                                next_tool = next_tool.saturating_add(1);
                                block_to_tool.insert(s.content_block_index, idx);
                                let ev = ProviderEvent::ToolCallDelta(ToolCallDelta {
                                    index: idx,
                                    id: Some(tu.tool_use_id),
                                    name: Some(tu.name),
                                    arguments_delta: String::new(),
                                    thought_signature: None,
                                });
                                return Some((Ok(ev), (Some(rx), None, block_to_tool, next_tool)));
                            }
                        }
                        Ok(Some(ConverseStreamOutput::ContentBlockDelta(d))) => match d.delta {
                            Some(ContentBlockDelta::Text(t)) => {
                                return Some((
                                    Ok(ProviderEvent::Delta(t)),
                                    (Some(rx), None, block_to_tool, next_tool),
                                ));
                            }
                            Some(ContentBlockDelta::ToolUse(tu)) if !tu.input.is_empty() => {
                                if let Some(&idx) = block_to_tool.get(&d.content_block_index) {
                                    let ev = ProviderEvent::ToolCallDelta(ToolCallDelta {
                                        index: idx,
                                        id: None,
                                        name: None,
                                        arguments_delta: tu.input,
                                        thought_signature: None,
                                    });
                                    return Some((Ok(ev), (Some(rx), None, block_to_tool, next_tool)));
                                }
                            }
                            _ => {}
                        },
                        Ok(Some(ConverseStreamOutput::MessageStop(m))) => {
                            if let Some(n) = Native::finish(m.stop_reason.as_str()) {
                                return Some((
                                    Ok(ProviderEvent::Native(n)),
                                    (Some(rx), None, block_to_tool, next_tool),
                                ));
                            }
                        }
                        Ok(Some(ConverseStreamOutput::Metadata(m))) => {
                            if let Some(u) = m.usage {
                                let cache_read = u
                                    .cache_read_input_tokens
                                    .filter(|v| *v >= 0)
                                    .map(i64::from)
                                    .unwrap_or(0);
                                let cache_write = u
                                    .cache_write_input_tokens
                                    .filter(|v| *v >= 0)
                                    .map(i64::from)
                                    .unwrap_or(0);
                                let ev = ProviderEvent::Usage {
                                    input: i64::from(u.input_tokens)
                                        .max(0)
                                        .saturating_add(cache_read)
                                        .saturating_add(cache_write),
                                    output: i64::from(u.output_tokens).max(0),
                                };
                                let counts = [
                                    ("cacheReadInputTokens", u.cache_read_input_tokens),
                                    ("cacheWriteInputTokens", u.cache_write_input_tokens),
                                ];
                                let mut native = Native::default();
                                for (k, v) in counts {
                                    if let Some(v) = v.filter(|v| *v >= 0) {
                                        native.usage.insert(k, i64::from(v));
                                    }
                                }
                                if native.usage.is_empty() {
                                    return Some((Ok(ev), (Some(rx), None, block_to_tool, next_tool)));
                                }
                                return Some((
                                    Ok(ProviderEvent::Native(native)),
                                    (Some(rx), Some(ev), block_to_tool, next_tool),
                                ));
                            }
                        }
                        // Metadata (usage) follows MessageStop, so the end is the stream's end.
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            return Some((Ok(ProviderEvent::Done), (None, None, block_to_tool, next_tool)));
                        }
                        Err(e) => return Some((Err(classify(e)), (None, None, block_to_tool, next_tool))),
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
            let (vec, item_tokens) = parse_embed_item(out.body().as_ref())?;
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

fn parse_embed_item(body: &[u8]) -> Result<(Vec<f32>, i64), ProviderError> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| ProviderError::ambiguous("invalid bedrock embedding body"))?;
    let vec: Vec<f32> = serde_json::from_value(v["embedding"].clone())
        .map_err(|_| ProviderError::ambiguous("invalid bedrock embedding"))?;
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
