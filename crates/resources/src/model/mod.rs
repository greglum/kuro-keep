//! Model providers behind one small enum: the Bedrock adapter and the deterministic HTTP
//! fixture. Both stream generation events and return embeddings with usage. Neither retries.

pub mod bedrock;
pub mod http_fixture;

use std::{pin::Pin, time::Duration};

use futures::Stream;
use serde::{Deserialize, Serialize};

use crate::config::{ModelConfig, ProviderKind};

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

pub enum Provider {
    Bedrock(bedrock::Bedrock),
    Fixture(http_fixture::Fixture),
}

impl Provider {
    pub async fn build(cfg: &ModelConfig, timeout: Duration) -> Result<Self, String> {
        match cfg.provider {
            ProviderKind::Bedrock => {
                let region = cfg.region.clone().ok_or("bedrock needs a region")?;
                Ok(Self::Bedrock(bedrock::Bedrock::new(region, timeout).await))
            }
            ProviderKind::HttpFixture => {
                let endpoint = cfg.endpoint.clone().ok_or("http_fixture needs an endpoint")?;
                Ok(Self::Fixture(http_fixture::Fixture::new(endpoint, timeout)?))
            }
        }
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        match self {
            Self::Bedrock(b) => b.generate(req).await,
            Self::Fixture(f) => f.generate(req).await,
        }
    }

    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        match self {
            Self::Bedrock(b) => b.embed(req).await,
            Self::Fixture(f) => f.embed(req).await,
        }
    }
}
