//! Model providers behind one small enum, one adapter per wire protocol: Bedrock, the
//! OpenAI-compatible HTTP API, Anthropic Messages, Gemini (API and Vertex AI), Cohere v2, and the
//! deterministic HTTP fixture (inline resources only). Each streams generation events and returns
//! embeddings with usage. None retries.

pub mod anthropic;
pub(crate) mod auth;
pub mod bedrock;
pub mod cohere;
pub mod gemini;
mod gemini_embed;
pub mod http_fixture;
mod native;
pub mod openai;
mod sse;
pub mod tools;

pub use auth::AuthHeader;
pub use native::{Native, TokenBreakdown};
pub use tools::{ToolCall, ToolCallDelta, ToolChoice, ToolDefinition};

use std::{pin::Pin, time::Duration};

use futures::Stream;
use kernel::ApiError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{connection::Auth, egress};

#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    Delta(String),
    ToolCallDelta(ToolCallDelta),
    Usage {
        input: i64,
        output: i64,
    },
    /// Provider-native finish reason and usage counts, merged by the caller (later wins).
    Native(Native),
    Done,
}

/// A provider failure. The cause is logged where it happens; callers see only whether the
/// failure proves that no request reached the provider (so no charge can exist).
#[derive(Debug, Clone, Copy)]
pub struct ProviderError {
    pub no_charge_proof: bool,
}

impl ProviderError {
    /// `cause` is a fixed description: provider errors can echo prompts or bodies, so their
    /// text is never logged.
    pub fn ambiguous(cause: &'static str) -> Self {
        tracing::warn!(cause, "model provider failed");
        Self {
            no_charge_proof: false,
        }
    }

    pub fn not_sent(cause: &'static str) -> Self {
        tracing::warn!(cause, "model request was not sent");
        Self {
            no_charge_proof: true,
        }
    }
}

pub type EventStream = Pin<Box<dyn Stream<Item = Result<ProviderEvent, ProviderError>> + Send>>;

/// Structured stream item emitted by `generate::own_stream` so app SSE, OpenAI chat/SSE, and MCP
/// `model__*` share one tracked owner, dispatch, disconnect-draining, and accounting pipeline.
#[derive(Debug)]
pub(crate) enum StreamMsg {
    Start(Value),
    Delta(String),
    ToolCallDelta(ToolCallDelta),
    Usage {
        usage_json: Value,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        breakdown: TokenBreakdown,
    },
    Done {
        finish_reason: Option<&'static str>,
        native: Option<Value>,
    },
    Error {
        code: &'static str,
        no_charge: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl Message {
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn char_count(&self) -> usize {
        let opt = |s: &Option<String>| s.as_ref().map_or(0, |v| v.chars().count());
        let tc: usize = self
            .tool_calls
            .iter()
            .map(|t| {
                t.id.chars().count()
                    + t.name.chars().count()
                    + t.arguments.chars().count()
                    + opt(&t.thought_signature)
            })
            .sum();
        self.content.chars().count() + opt(&self.tool_call_id) + opt(&self.tool_name) + tc
    }

    pub fn has_tool_history(messages: &[Self]) -> bool {
        messages
            .iter()
            .any(|m| m.role == Role::Tool || !m.tool_calls.is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    Tool,
}

pub struct GenerateRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    /// Stored request hash; the fixture records dispatches by it.
    pub request_hash: String,
    /// Structured output constraint (`model.decide` or `/v1/chat/completions` `response_format`).
    /// Adapters with native structured output send it (OpenAI-compatible presets that allow it,
    /// Gemini, and the fixture); `model.decide` also enforces its contract locally.
    pub response_format: Option<ResponseFormat>,
    /// Provider options checked at admission against the resource's capability matrix; each
    /// adapter sends only its own namespace.
    pub provider_options: Option<crate::capabilities::ProviderOptions>,
    /// Optional normalized function tool definitions (`/v1/chat/completions`).
    pub tools: Vec<ToolDefinition>,
    /// Optional normalized `tool_choice` directive (`/v1/chat/completions`).
    pub tool_choice: Option<ToolChoice>,
    /// Optional `parallel_tool_calls` constraint (`/v1/chat/completions`).
    pub parallel_tool_calls: Option<bool>,
    /// W3C `traceparent`/`tracestate` forwarded to outbound HTTP providers when telemetry is active.
    pub trace: Option<kernel::trace_context::OutboundTrace>,
}

/// A JSON Schema the answer must match. `strict` is OpenAI's strict mode, set only for schemas it
/// accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResponseSchema {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub schema: serde_json::Value,
    pub strict: bool,
}

/// Normalized structured output format forwarded to supporting adapters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    JsonObject,
    JsonSchema(ResponseSchema),
}

pub struct EmbedRequest {
    pub model: String,
    pub inputs: Vec<String>,
    pub dimensions: u32,
    pub request_hash: String,
    pub purpose: EmbedPurpose,
    pub trace: Option<kernel::trace_context::OutboundTrace>,
}

/// What the vectors are for. Cohere (`input_type`) and Gemini (task type) embed queries and
/// documents differently; the OpenAI-compatible protocol, Bedrock and the fixture ignore it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EmbedPurpose {
    /// Text stored for search: corpus chunks, and app embed calls by default.
    #[default]
    Document,
    /// A search query: vector search's query embedding.
    Query,
}

#[derive(Debug, Clone)]
pub struct EmbedResult {
    pub vectors: Vec<Vec<f32>>,
    pub input_tokens: i64,
    /// Provider usage counts as sent (fixed field lists), where the protocol reports any.
    pub native: Native,
}

/// Where a model resource's requests go: an inline provider or a resolved connection.
/// Compared with the cached client's wire, so an edited connection builds a new client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wire {
    Bedrock {
        region: String,
    },
    /// The inline test fixture. Its endpoint passes the egress policy as a private network:
    /// local hosts are allowed, link-local and metadata addresses never are.
    Fixture {
        endpoint: String,
    },
    OpenAi(OpenAiWire),
    Anthropic(HttpWire),
    /// `vertex`: Vertex AI URL shape and `:predict` embeddings instead of the Gemini API's.
    Gemini {
        http: HttpWire,
        vertex: bool,
    },
    Cohere(HttpWire),
}

/// An HTTP connection's endpoint and credential, for protocols without per-preset wire flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpWire {
    pub base_url: String,
    pub auth: Auth,
    /// Anthropic: the `anthropic-version` header.
    pub api_version: Option<String>,
    pub reach: egress::Reach,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiWire {
    pub base_url: String,
    pub auth: Auth,
    pub api_version: Option<String>,
    pub sends_dimensions: bool,
    /// Send the output cap as `max_completion_tokens` (OpenAI, Azure OpenAI) or `max_tokens`.
    pub max_completion_tokens: bool,
    /// The preset accepts `response_format: {type: "json_schema"}` (decisions).
    pub structured_output: bool,
    pub reach: egress::Reach,
}

pub enum Provider {
    Bedrock(bedrock::Bedrock),
    Fixture(http_fixture::Fixture),
    OpenAi(openai::OpenAi),
    Anthropic(anthropic::Anthropic),
    Gemini(gemini::Gemini),
    Cohere(cohere::Cohere),
}

impl Provider {
    /// OpenTelemetry GenAI semantic convention `gen_ai.provider.name`.
    pub fn otel_name(&self) -> &'static str {
        match self {
            Self::Bedrock(_) => "aws.bedrock",
            Self::Fixture(_) => "kurokeep.fixture",
            Self::OpenAi(_) => "openai",
            Self::Anthropic(_) => "anthropic",
            Self::Gemini(_) => "gcp.gemini",
            Self::Cohere(_) => "cohere",
        }
    }

    /// Build a client. A connection credential is read under the connection scope from
    /// `secrets_dir`; an unreadable one is `unavailable`, like a resource pool's.
    pub async fn build(
        wire: &Wire,
        timeout: Duration,
        secrets_dir: &std::path::Path,
    ) -> Result<Self, ApiError> {
        match wire {
            Wire::Bedrock { region } => Ok(Self::Bedrock(
                bedrock::Bedrock::new(region.clone(), timeout).await,
            )),
            Wire::Fixture { endpoint } => {
                let reach = egress::Reach {
                    allow_private: true,
                    private_only: false,
                };
                let http = http_client(timeout, reach).map_err(ApiError::internal)?;
                Ok(Self::Fixture(http_fixture::Fixture::new(endpoint.clone(), http)))
            }
            Wire::OpenAi(w) => {
                let (http, auth) = auth::connect(&w.auth, w.reach, timeout, secrets_dir).await?;
                Ok(Self::OpenAi(openai::OpenAi::new(w, auth, http)))
            }
            Wire::Anthropic(w) => {
                let (http, auth) = auth::connect(&w.auth, w.reach, timeout, secrets_dir).await?;
                Ok(Self::Anthropic(anthropic::Anthropic::new(w, auth, http)))
            }
            Wire::Gemini { http: w, vertex } => {
                let (http, auth) = auth::connect(&w.auth, w.reach, timeout, secrets_dir).await?;
                Ok(Self::Gemini(gemini::Gemini::new(w, *vertex, auth, http)))
            }
            Wire::Cohere(w) => {
                let (http, auth) = auth::connect(&w.auth, w.reach, timeout, secrets_dir).await?;
                Ok(Self::Cohere(cohere::Cohere::new(w, auth, http)))
            }
        }
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        match self {
            Self::Bedrock(b) => b.generate(req).await,
            Self::Fixture(f) => f.generate(req).await,
            Self::OpenAi(o) => o.generate(req).await,
            Self::Anthropic(a) => a.generate(req).await,
            Self::Gemini(g) => g.generate(req).await,
            Self::Cohere(c) => c.generate(req).await,
        }
    }

    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        match self {
            Self::Bedrock(b) => b.embed(req).await,
            Self::Fixture(f) => f.embed(req).await,
            Self::OpenAi(o) => o.embed(req).await,
            // Anthropic has no embeddings API; connections refuse `model.embed` when saved.
            Self::Anthropic(_) => Err(ProviderError::not_sent("protocol has no embeddings")),
            Self::Gemini(g) => g.embed(req).await,
            Self::Cohere(c) => c.embed(req).await,
        }
    }
}

/// HTTP client for provider endpoints: no retries, no redirects, no proxy from the
/// environment. Names resolve through the egress policy, which checks every address and
/// connects only to the checked ones; IP literals were checked when saved and at admission.
pub fn http_client(timeout: Duration, reach: egress::Reach) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5).min(timeout))
        .read_timeout(timeout)
        .dns_resolver(std::sync::Arc::new(egress::Pinned { reach }))
        .https_only(!reach.allow_private)
        .build()
        .map_err(|e| format!("cannot build provider client: {e}"))
}

/// A fixed description of an HTTP failure; error text can echo request content.
fn http_kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "provider request timed out"
    } else if e.is_connect() {
        "provider connection failed or was refused by egress policy"
    } else if e.is_body() || e.is_decode() {
        "provider body failed"
    } else {
        "provider request failed"
    }
}

/// A send failure. Only a failure to connect (refused, DNS, egress policy, TLS handshake) or to
/// build the request proves that no request bytes reached the provider.
pub(crate) fn send_error(e: reqwest::Error) -> ProviderError {
    if e.is_connect() || e.is_builder() {
        ProviderError::not_sent(http_kind(&e))
    } else {
        ProviderError::ambiguous(http_kind(&e))
    }
}

/// A non-success status. The request arrived, so it is ambiguous; the body is never read
/// because it can echo the prompt.
pub(crate) fn status_error(status: reqwest::StatusCode) -> ProviderError {
    ProviderError::ambiguous(match status.as_u16() {
        429 => "provider rate limited the request",
        400..=499 => "provider rejected the request",
        _ => "provider returned a server error",
    })
}

/// Read a whole response body, refusing one larger than `cap` bytes. Too large is ambiguous:
/// the request arrived.
pub(crate) async fn read_capped(resp: reqwest::Response, cap: usize) -> Result<Vec<u8>, ProviderError> {
    use futures::StreamExt;
    let mut body = Vec::new();
    let mut chunks = resp.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| body_error(&e))?;
        if body.len() + chunk.len() > cap {
            return Err(ProviderError::ambiguous("provider response too large"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Read a whole embed answer as JSON, refusing one larger than `cap` bytes.
pub(crate) async fn read_json(resp: reqwest::Response, cap: usize) -> Result<Value, ProviderError> {
    let body = read_capped(resp, cap).await?;
    serde_json::from_slice(&body).map_err(|_| ProviderError::ambiguous("invalid provider embed body"))
}

/// Exactly `inputs` vectors of `dims` floats; a server that ignored the dimension fails here.
pub(crate) fn vectors(v: &Value, inputs: usize, dims: usize) -> Result<Vec<Vec<f32>>, ProviderError> {
    let vectors: Vec<Vec<f32>> = serde_json::from_value(v.clone())
        .map_err(|_| ProviderError::ambiguous("invalid provider embedding"))?;
    if vectors.len() != inputs || vectors.iter().any(|x| x.len() != dims) {
        return Err(ProviderError::ambiguous("provider embed shape mismatch"));
    }
    Ok(vectors)
}

/// Chat messages with the system prompt first as role `system` (OpenAI-compatible and Cohere).
fn chat_messages(req: &GenerateRequest) -> Vec<Value> {
    let mut out = Vec::with_capacity(req.messages.len() + usize::from(req.system.is_some()));
    if let Some(s) = &req.system {
        out.push(json!({ "role": "system", "content": s }));
    }
    for m in &req.messages {
        match m.role {
            Role::User => out.push(json!({ "role": "user", "content": m.content })),
            Role::Assistant => {
                if m.tool_calls.is_empty() {
                    out.push(json!({ "role": "assistant", "content": m.content }));
                } else {
                    let tcs: Vec<Value> = m
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            let mut obj = json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments,
                                },
                            });
                            if let Some(sig) = &tc.thought_signature {
                                obj["extra_content"] = json!({
                                    "google": { "thought_signature": sig }
                                });
                            }
                            obj
                        })
                        .collect();
                    let content = if m.content.is_empty() {
                        Value::Null
                    } else {
                        Value::String(m.content.clone())
                    };
                    out.push(json!({
                        "role": "assistant",
                        "content": content,
                        "tool_calls": tcs,
                    }));
                }
            }
            Role::Tool => {
                let mut obj = json!({
                    "role": "tool",
                    "content": m.content,
                });
                if let Some(id) = &m.tool_call_id {
                    obj["tool_call_id"] = json!(id);
                }
                out.push(obj);
            }
        }
    }
    out
}

/// Largest embed response accepted: about 32 bytes per JSON number plus room for the envelope,
/// never more than 64 MiB.
pub(crate) fn embed_cap(inputs: usize, dimensions: u32) -> usize {
    (64usize << 10)
        .saturating_add(inputs.saturating_mul(dimensions as usize).saturating_mul(32))
        .min(64 << 20)
}

/// A body read failure after the response started.
pub(crate) fn body_error(e: &reqwest::Error) -> ProviderError {
    ProviderError::ambiguous(http_kind(e))
}
