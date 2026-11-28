//! Amazon Bedrock adapter: ConverseStream for generation, InvokeModel for Titan Text
//! Embeddings V2. SDK retries are disabled and timeouts are explicit. Credentials come from the
//! default chain (the EC2 instance role). Only request construction is exercised in tests.

use std::time::Duration;

use aws_sdk_bedrockruntime::{
    Client,
    config::{BehaviorVersion, Region, retry::RetryConfig, timeout::TimeoutConfig},
    error::SdkError,
    operation::converse_stream::builders::ConverseStreamFluentBuilder,
    primitives::Blob,
    types::{
        ContentBlock, ContentBlockDelta, ConversationRole, ConverseStreamOutput, InferenceConfiguration,
        Message as BrMessage, SystemContentBlock,
    },
};
use serde_json::{Value, json};

use super::{
    EmbedRequest, EmbedResult, EventStream, GenerateRequest, Native, ProviderError, ProviderEvent, Role,
};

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

    pub fn converse_request(client: &Client, req: &GenerateRequest) -> ConverseStreamFluentBuilder {
        let messages = req
            .messages
            .iter()
            .filter_map(|m| {
                let role = match m.role {
                    Role::User => ConversationRole::User,
                    Role::Assistant => ConversationRole::Assistant,
                };
                BrMessage::builder()
                    .role(role)
                    .content(ContentBlock::Text(m.content.clone()))
                    .build()
                    .ok()
            })
            .collect();
        let max_tokens = i32::try_from(req.max_tokens).unwrap_or(i32::MAX);
        let mut b = client
            .converse_stream()
            .model_id(&req.model)
            .set_messages(Some(messages))
            .inference_config(InferenceConfiguration::builder().max_tokens(max_tokens).build());
        if let Some(s) = &req.system {
            b = b.system(SystemContentBlock::Text(s.clone()));
        }
        b
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        let out = Self::converse_request(&self.client, &req)
            .send()
            .await
            .map_err(classify)?;
        // `next`: an event held back because one stream item became two.
        let start = (Some(out.stream), None::<ProviderEvent>);
        let stream = futures::stream::unfold(start, |(rx, next)| async move {
            let mut rx = rx?;
            if let Some(ev) = next {
                return Some((Ok(ev), (Some(rx), None)));
            }
            loop {
                match rx.recv().await {
                    Ok(Some(ConverseStreamOutput::ContentBlockDelta(d))) => {
                        if let Some(ContentBlockDelta::Text(t)) = d.delta {
                            return Some((Ok(ProviderEvent::Delta(t)), (Some(rx), None)));
                        }
                    }
                    Ok(Some(ConverseStreamOutput::MessageStop(m))) => {
                        if let Some(n) = Native::finish(m.stop_reason.as_str()) {
                            return Some((Ok(ProviderEvent::Native(n)), (Some(rx), None)));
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
                                return Some((Ok(ev), (Some(rx), None)));
                            }
                            return Some((Ok(ProviderEvent::Native(native)), (Some(rx), Some(ev))));
                        }
                    }
                    // Metadata (usage) follows MessageStop, so the end is the stream's end.
                    Ok(Some(_)) => {}
                    Ok(None) => return Some((Ok(ProviderEvent::Done), (None, None))),
                    Err(e) => return Some((Err(classify(e)), (None, None))),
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
            let v: Value = serde_json::from_slice(out.body().as_ref())
                .map_err(|_| ProviderError::ambiguous("invalid bedrock embedding body"))?;
            let vec: Vec<f32> = serde_json::from_value(v["embedding"].clone())
                .map_err(|_| ProviderError::ambiguous("invalid bedrock embedding"))?;
            tokens += v["inputTextTokenCount"]
                .as_i64()
                .ok_or_else(|| ProviderError::ambiguous("embedding without token count"))?;
            vectors.push(vec);
        }
        Ok(EmbedResult {
            vectors,
            input_tokens: tokens,
            native: Native::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use aws_sdk_bedrockruntime::config::Credentials;

    use super::*;
    use crate::model::Message;

    /// Builds the client and a ConverseStream request without sending anything.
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
            messages: vec![Message {
                role: Role::User,
                content: "hello".into(),
            }],
            max_tokens: 64,
            request_hash: "h".into(),
            response_schema: None,
            provider_options: None,
        };
        let built = Bedrock::converse_request(&client, &req);
        let input = built.as_input();
        assert_eq!(input.get_model_id().as_deref(), Some("amazon.nova-micro-v1:0"));
        assert_eq!(input.get_messages().as_ref().map(Vec::len), Some(1));
        assert_eq!(
            input.get_inference_config().as_ref().and_then(|c| c.max_tokens()),
            Some(64)
        );
    }
}
