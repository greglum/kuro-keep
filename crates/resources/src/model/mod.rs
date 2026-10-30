//! Model providers behind one small enum, one adapter per wire protocol: Bedrock, the
//! OpenAI-compatible HTTP API, and the deterministic HTTP fixture (inline resources only). Each streams generation
//! events and returns embeddings with usage. None retries.

pub mod bedrock;
pub mod http_fixture;
pub mod openai;
mod sse;

use std::{pin::Pin, time::Duration};

use futures::Stream;
use kernel::{ApiError, Code};
use serde::{Deserialize, Serialize};

use crate::{
    connection::{Auth, AuthKind, secrets},
    egress,
};

#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    Delta(String),
    Usage { input: i64, output: i64 },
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

pub struct GenerateRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    /// Stored request hash; the fixture records dispatches by it.
    pub request_hash: String,
}

pub struct EmbedRequest {
    pub model: String,
    pub inputs: Vec<String>,
    pub dimensions: u32,
    pub request_hash: String,
}

#[derive(Debug, Clone)]
pub struct EmbedResult {
    pub vectors: Vec<Vec<f32>>,
    pub input_tokens: i64,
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiWire {
    pub base_url: String,
    pub auth: Auth,
    pub api_version: Option<String>,
    pub sends_dimensions: bool,
    /// Send the output cap as `max_completion_tokens` (OpenAI, Azure OpenAI) or `max_tokens`.
    pub max_completion_tokens: bool,
    pub allow_private_network: bool,
}

pub enum Provider {
    Bedrock(bedrock::Bedrock),
    Fixture(http_fixture::Fixture),
    OpenAi(openai::OpenAi),
}

impl Provider {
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
                let http = http_client(timeout, true).map_err(ApiError::internal)?;
                Ok(Self::Fixture(http_fixture::Fixture::new(endpoint.clone(), http)))
            }
            Wire::OpenAi(w) => {
                let http = http_client(timeout, w.allow_private_network).map_err(ApiError::internal)?;
                let secret = match (&w.auth.kind, &w.auth.secret) {
                    (AuthKind::None, _) => Ok(None),
                    (_, Some(r)) => secrets::resolve(r, secrets_dir).await.map(Some),
                    (_, None) => Err("connection auth has no secret reference"),
                };
                let client = secret
                    .and_then(|s| openai::OpenAi::new(w, s, http))
                    .map_err(|cause| {
                        tracing::error!(cause, "model connection unavailable");
                        ApiError::new(Code::Unavailable)
                    })?;
                Ok(Self::OpenAi(client))
            }
        }
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        match self {
            Self::Bedrock(b) => b.generate(req).await,
            Self::Fixture(f) => f.generate(req).await,
            Self::OpenAi(o) => o.generate(req).await,
        }
    }

    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        match self {
            Self::Bedrock(b) => b.embed(req).await,
            Self::Fixture(f) => f.embed(req).await,
            Self::OpenAi(o) => o.embed(req).await,
        }
    }
}

/// HTTP client for provider endpoints: no retries, no redirects, no proxy from the
/// environment. Names resolve through the egress policy, which checks every address and
/// connects only to the checked ones; IP literals were checked when saved.
pub fn http_client(timeout: Duration, allow_private: bool) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5).min(timeout))
        .read_timeout(timeout)
        .dns_resolver(std::sync::Arc::new(egress::Pinned { allow_private }))
        .https_only(!allow_private)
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
