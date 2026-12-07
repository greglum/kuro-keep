//! Amazon Bedrock adapter: ConverseStream for generation, InvokeModel for Titan Text
//! Embeddings V2. SDK retries are disabled and timeouts are explicit. Credentials come from the
//! AWS default chain, including host-vended credentials (see `docs/BEDROCK-CREDENTIALS.md`).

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
        AnyToolChoice, AutoToolChoice, CachePointBlock, CachePointType, ContentBlock, ConversationRole,
        InferenceConfiguration, Message as BrMessage, SpecificToolChoice, SystemContentBlock, Tool,
        ToolChoice as BrToolChoice, ToolConfiguration, ToolInputSchema, ToolResultBlock,
        ToolResultContentBlock, ToolSpecification, ToolUseBlock,
    },
};
use aws_smithy_types::{Document, Number};
use serde_json::{Value, json};

#[cfg(test)]
use super::ToolCallDelta;
use super::{
    EmbedRequest, EmbedResult, EventStream, GenerateRequest, Native, ProviderError, ProviderEvent, Role,
    ToolChoice, tools::parse_arguments_object,
};
#[cfg(test)]
use aws_sdk_bedrockruntime::types::{ContentBlockDelta, ContentBlockStart, ConverseStreamOutput};
#[cfg(test)]
use converse_stream::NORMAL_STOP;
use converse_stream::StreamState;

mod converse_stream;

pub(crate) fn inference_config(req: &GenerateRequest, max_tokens: i32) -> InferenceConfiguration {
    let mut config = InferenceConfiguration::builder().max_tokens(max_tokens);
    config = config.set_temperature(req.sampling.temperature);
    config = config.set_top_p(req.sampling.top_p);
    if !req.sampling.stop.is_empty() {
        config = config.set_stop_sequences(Some(req.sampling.stop.clone()));
    }
    config.build()
}

/// A Converse `cachePoint` (the default 5 minute cache), only for Anthropic models: other
/// Bedrock models price or refuse cache points differently, and breakpoints only come from the
/// Anthropic Messages gateway.
fn cache_point(req: &GenerateRequest) -> Option<CachePointBlock> {
    if !req.model.contains("anthropic.") {
        return None;
    }
    CachePointBlock::builder()
        .r#type(CachePointType::Default)
        .build()
        .ok()
}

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
                Err(ProviderError::not_sent_with_fault(
                    "bedrock document contains unrepresentable number",
                    false,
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

fn classify_http<E>(e: SdkError<E, aws_sdk_bedrockruntime::config::http::HttpResponse>) -> ProviderError {
    match e {
        // The request was never built, so nothing was sent and the fault is not the target's.
        SdkError::ConstructionFailure(_) => {
            ProviderError::not_sent_with_fault("bedrock request construction failed", false)
        }
        SdkError::TimeoutError(_) => ProviderError::ambiguous("bedrock timed out"),
        SdkError::DispatchFailure(_) => ProviderError::ambiguous("bedrock dispatch failed"),
        SdkError::ResponseError(_) => ProviderError::ambiguous("bedrock response unreadable"),
        SdkError::ServiceError(ctx) => {
            let target_fault = super::http::is_target_fault_status(ctx.raw().status().as_u16());
            ProviderError::ambiguous_with_fault("bedrock service error", target_fault)
        }
        _ => ProviderError::ambiguous("bedrock request failed"),
    }
}

fn classify_stream<R>(
    e: SdkError<aws_sdk_bedrockruntime::types::error::ConverseStreamOutputError, R>,
) -> ProviderError {
    match e {
        SdkError::ConstructionFailure(_) => {
            ProviderError::not_sent_with_fault("bedrock request construction failed", false)
        }
        SdkError::TimeoutError(_) => ProviderError::ambiguous("bedrock timed out"),
        SdkError::DispatchFailure(_) => ProviderError::ambiguous("bedrock dispatch failed"),
        SdkError::ResponseError(_) => ProviderError::ambiguous("bedrock response unreadable"),
        SdkError::ServiceError(ctx) => {
            let target_fault = !ctx.err().is_validation_exception();
            ProviderError::ambiguous_with_fault("bedrock service error", target_fault)
        }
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
        let point = cache_point(req);
        // The cache point that follows a marked unit, when the model takes one.
        let after = |marked: bool| point.clone().filter(|_| marked);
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
        for (i, m) in req.messages.iter().enumerate() {
            let marked = req.cache.message(i);
            match m.role {
                Role::Tool => {
                    if let Ok(tr) = ToolResultBlock::builder()
                        .tool_use_id(m.tool_call_id.as_deref().unwrap_or_default())
                        .content(ToolResultContentBlock::Text(m.content.clone()))
                        .build()
                    {
                        pending_results.push(ContentBlock::ToolResult(tr));
                        pending_results.extend(after(marked).map(ContentBlock::CachePoint));
                    }
                }
                Role::User => {
                    flush_results(&mut messages, &mut pending_results);
                    let mut content = vec![ContentBlock::Text(m.content.clone())];
                    content.extend(after(marked && !m.content.is_empty()).map(ContentBlock::CachePoint));
                    if let Ok(msg) = BrMessage::builder()
                        .role(ConversationRole::User)
                        .set_content(Some(content))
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
                    let has_content = !m.content.is_empty() || !m.tool_calls.is_empty();
                    blocks.extend(after(marked && has_content).map(ContentBlock::CachePoint));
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
            .inference_config(inference_config(req, max_tokens));
        // Split the system text only where a cache point follows; otherwise send it whole.
        match (&req.system, &point) {
            (Some(s), Some(p)) => {
                for (text, marked) in req.cache.system_blocks(s) {
                    b = b.system(SystemContentBlock::Text(text.to_owned()));
                    if marked {
                        b = b.system(SystemContentBlock::CachePoint(p.clone()));
                    }
                }
            }
            (Some(s), None) => b = b.system(SystemContentBlock::Text(s.clone())),
            (None, _) => {}
        }
        let has_tool_history = req
            .messages
            .iter()
            .any(|m| m.role == Role::Tool || !m.tool_calls.is_empty());
        let skip_tools = matches!(req.tool_choice, Some(ToolChoice::None)) && !has_tool_history;
        if !req.tools.is_empty() && !skip_tools {
            let mut tc_builder = ToolConfiguration::builder();
            for (i, t) in req.tools.iter().enumerate() {
                let schema_doc = json_to_document(&t.parameters)?;
                let mut spec = ToolSpecification::builder()
                    .name(&t.name)
                    .input_schema(ToolInputSchema::Json(schema_doc));
                if let Some(desc) = &t.description {
                    spec = spec.description(desc);
                }
                if let Ok(built) = spec.build() {
                    tc_builder = tc_builder.tools(Tool::ToolSpec(built));
                    if let Some(p) = after(req.cache.tool(i)) {
                        tc_builder = tc_builder.tools(Tool::CachePoint(p));
                    }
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
            .map_err(classify_http)?;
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
                    Err(e) => return Some((Err(classify_stream(e)), (None, VecDeque::new(), state))),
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
                    let err = classify_http(e);
                    ProviderError {
                        no_charge_proof: first && err.no_charge_proof,
                        target_fault: err.target_fault,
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
