//! OpenAI-compatible adapter: `POST {base}/chat/completions` with `stream: true` (SSE) and
//! `POST {base}/embeddings`. Covers OpenAI, Azure OpenAI (`api-key` header and `api-version`
//! query), Ollama (`/v1`), vLLM and Hugging Face TGI/TEI through connection presets.
//!
//! Charge evidence: only a failure to connect or to build the request is `not_sent`. Every
//! status (4xx included: the request arrived), body failure and timeout is ambiguous.
//! Request and response bodies and provider error text are never logged.

use serde_json::{Value, json};

use super::{
    AuthHeader, EmbedRequest, EmbedResult, EventStream, GenerateRequest, Native, OpenAiWire, ProviderError,
    ToolChoice, auth, chat_messages, embed_cap, read_json, sse,
};

pub struct OpenAi {
    base: String,
    api_version: Option<String>,
    sends_dimensions: bool,
    max_completion_tokens: bool,
    structured_output: bool,
    auth: Option<AuthHeader>,
    http: reqwest::Client,
}

impl OpenAi {
    /// `auth` is the connection's credential header (`None` for auth kind `none`).
    pub fn new(w: &OpenAiWire, auth: Option<AuthHeader>, http: reqwest::Client) -> Self {
        Self {
            base: w.base_url.trim_end_matches('/').to_owned(),
            api_version: w.api_version.clone(),
            sends_dimensions: w.sends_dimensions,
            max_completion_tokens: w.max_completion_tokens,
            structured_output: w.structured_output,
            auth,
            http,
        }
    }

    /// Send `body` to `path`, with Azure OpenAI's `api-version` query when the connection sets one.
    async fn send(
        &self,
        path: &str,
        body: &Value,
        trace: Option<&kernel::trace_context::OutboundTrace>,
    ) -> Result<reqwest::Response, ProviderError> {
        let mut url = format!("{}/{path}", self.base);
        if let Some(v) = &self.api_version {
            url = url::Url::parse_with_params(&url, [("api-version", v)])
                .map_err(|_| ProviderError::not_sent("connection base_url is invalid"))?
                .into();
        }
        let req = auth::post(&self.http, &url, self.auth.as_ref(), body)?;
        auth::send(auth::with_trace(req, trace)).await
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        let body = chat_body(&req, self.max_completion_tokens, self.structured_output);
        let resp = self.send("chat/completions", &body, req.trace.as_ref()).await?;
        Ok(sse::events(resp, sse::stream_cap(req.max_tokens)))
    }

    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        let mut body = json!({ "model": req.model, "input": req.inputs, "encoding_format": "float" });
        if self.sends_dimensions {
            body["dimensions"] = json!(req.dimensions);
        }
        let resp = self.send("embeddings", &body, req.trace.as_ref()).await?;
        let v = read_json(resp, embed_cap(req.inputs.len(), req.dimensions)).await?;
        embed_result(&v, req.inputs.len(), req.dimensions as usize)
    }
}

/// OpenAI and Azure OpenAI take `max_completion_tokens` (reasoning models refuse the deprecated
/// `max_tokens`); vLLM, Ollama and TGI take `max_tokens`. A decision's schema goes out as
/// `response_format: {type: "json_schema", json_schema: {name, schema, strict}}` only when the
/// preset accepts it (`structured`); otherwise the prompt alone carries the contract.
pub(crate) fn chat_body(req: &GenerateRequest, max_completion_tokens: bool, structured: bool) -> Value {
    let cap = if max_completion_tokens {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    let mut body = json!({
        "model": req.model,
        "messages": chat_messages(req),
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    body[cap] = json!(req.max_tokens);
    // Admission checked the option against the resource's flags and the preset.
    if let Some(effort) = req
        .provider_options
        .as_ref()
        .and_then(|o| o.openai_compatible.as_ref())
        .and_then(|o| o.reasoning_effort)
    {
        body["reasoning_effort"] = json!(effort);
    }
    if let (true, Some(rf)) = (structured, &req.response_format) {
        body["response_format"] = match rf {
            super::ResponseFormat::JsonObject => json!({ "type": "json_object" }),
            super::ResponseFormat::JsonSchema(rs) => {
                let mut js = json!({
                    "name": rs.name,
                    "schema": rs.schema,
                    "strict": rs.strict,
                });
                if let Some(desc) = &rs.description {
                    js["description"] = json!(desc);
                }
                json!({
                    "type": "json_schema",
                    "json_schema": js,
                })
            }
        };
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let mut f = json!({
                    "name": t.name,
                    "parameters": t.parameters,
                });
                if let Some(desc) = &t.description {
                    f["description"] = json!(desc);
                }
                if let Some(strict) = t.strict {
                    f["strict"] = json!(strict);
                }
                json!({ "type": "function", "function": f })
            })
            .collect();
        body["tools"] = Value::Array(tools);
        if let Some(choice) = &req.tool_choice {
            body["tool_choice"] = match choice {
                ToolChoice::Auto => json!("auto"),
                ToolChoice::None => json!("none"),
                ToolChoice::Required => json!("required"),
                ToolChoice::Named { name } => json!({ "type": "function", "function": { "name": name } }),
            };
        }
        if let Some(parallel) = req.parallel_tool_calls {
            body["parallel_tool_calls"] = json!(parallel);
        }
    }
    super::sampling::apply_flat(&mut body, &req.sampling, "temperature", "top_p", "stop");
    body
}

/// `data[].embedding` ordered by `index`, with `usage.prompt_tokens`. The shape must match the
/// request exactly; a server that ignored `dimensions` fails here.
fn embed_result(v: &Value, inputs: usize, dims: usize) -> Result<EmbedResult, ProviderError> {
    let data = v["data"]
        .as_array()
        .ok_or_else(|| ProviderError::ambiguous("provider embed without data"))?;
    let mut vectors: Vec<Option<Vec<f32>>> = vec![None; inputs];
    for item in data {
        let slot = item["index"]
            .as_u64()
            .and_then(|i| vectors.get_mut(usize::try_from(i).ok()?))
            .ok_or_else(|| ProviderError::ambiguous("provider embed index out of range"))?;
        let vector: Vec<f32> = serde_json::from_value(item["embedding"].clone())
            .map_err(|_| ProviderError::ambiguous("invalid provider embedding"))?;
        if vector.len() != dims || slot.replace(vector).is_some() {
            return Err(ProviderError::ambiguous("provider embed shape mismatch"));
        }
    }
    let vectors: Vec<Vec<f32>> = vectors
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| ProviderError::ambiguous("provider embed shape mismatch"))?;
    let input_tokens = v["usage"]["prompt_tokens"]
        .as_i64()
        .filter(|t| *t >= 0)
        .ok_or_else(|| ProviderError::ambiguous("provider embed without usage"))?;
    Ok(EmbedResult {
        vectors,
        input_tokens,
        native: Native::counts(&v["usage"], &["prompt_tokens", "total_tokens"]).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embed_results_follow_index_and_check_shape() {
        let v = json!({
            "data": [
                { "index": 1, "embedding": [0.0, 1.0] },
                { "index": 0, "embedding": [1.0, 0.0] },
            ],
            "usage": { "prompt_tokens": 4, "total_tokens": 4 },
        });
        let r = embed_result(&v, 2, 2).expect("valid");
        assert_eq!(r.vectors, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        assert_eq!(r.input_tokens, 4);
        assert!(embed_result(&v, 2, 3).is_err(), "dimension mismatch");
        assert!(embed_result(&v, 3, 2).is_err(), "missing vector");
        let mut no_usage = v.clone();
        no_usage["usage"] = Value::Null;
        assert!(embed_result(&no_usage, 2, 2).is_err());
    }

    #[test]
    fn chat_body_preserves_thought_signature_strict_and_parallel_tool_calls() {
        use crate::model::{Message, Role, ToolCall, ToolDefinition};
        let req = GenerateRequest {
            model: "gemini-2.5-flash".into(),
            system: None,
            messages: vec![
                Message::text(Role::User, "Weather?"),
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "call_1".into(),
                        name: "get_weather".into(),
                        arguments: "{\"city\":\"SEA\"}".into(),
                        thought_signature: Some("sig_opaque_123".into()),
                    }],
                    tool_call_id: None,
                    tool_name: None,
                },
                Message {
                    role: Role::Tool,
                    content: "54F".into(),
                    tool_calls: Vec::new(),
                    tool_call_id: Some("call_1".into()),
                    tool_name: Some("get_weather".into()),
                },
            ],
            max_tokens: 64,
            request_hash: "h".into(),
            response_format: None,
            provider_options: None,
            tools: vec![ToolDefinition {
                name: "get_weather".into(),
                description: None,
                parameters: json!({"type":"object"}),
                strict: Some(true),
            }],
            tool_choice: Some(ToolChoice::Auto),
            parallel_tool_calls: Some(false),
            trace: None,
            cache: Default::default(),
            sampling: Default::default(),
        };
        let b = chat_body(&req, true, true);
        assert_eq!(b["parallel_tool_calls"], false);
        assert_eq!(b["tools"][0]["function"]["strict"], true);
        assert_eq!(
            b["messages"][1]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "sig_opaque_123"
        );
    }
}
