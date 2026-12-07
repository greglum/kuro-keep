//! Connection settings and their validation: protocol, preset, endpoint, region and auth.
//! Presets (`presets`) supply defaults and checks over one protocol; they never change how the
//! adapter speaks.

mod presets;

use kernel::{ApiError, secret::SecretRef};
use serde::{Deserialize, Serialize};

pub use presets::{completion_tokens, sends_dimensions, structured_output, supports};

use crate::egress;

macro_rules! define_protocols {
    ($( $(#[$meta:meta])* $variant:ident ),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
        #[serde(rename_all = "snake_case")]
        #[sqlx(type_name = "text", rename_all = "snake_case")]
        pub enum Protocol {
            $( $(#[$meta])* $variant, )+
        }

        impl Protocol {
            /// Every supported connection protocol, in declaration order.
            #[cfg(test)]
            pub const ALL: &'static [Self] = &[ $( Self::$variant, )+ ];
        }
    };
}

define_protocols! {
    OpenaiCompatible,
    Bedrock,
    Anthropic,
    Gemini,
    Cohere,
    /// Vector stores (`search.query` only; `search/`).
    Qdrant,
    Opensearch,
    Elasticsearch,
    Chroma,
    Weaviate,
    Milvus,
    Pinecone,
    /// Redis query engine (Redis 8, Redis Stack): RESP over TCP, not HTTP (`search/redis.rs`).
    Redis,
    /// Managed retrieval (`search.query` only; `search/managed/`): the service ranks.
    AzureAiSearch,
    BedrockKb,
    VertexAiSearch,
}

impl Protocol {
    /// A search connection (a vector store or a managed service): serves `search.query`, never a model capability.
    pub fn is_store(self) -> bool {
        matches!(
            self,
            Self::Qdrant
                | Self::Opensearch
                | Self::Elasticsearch
                | Self::Chroma
                | Self::Weaviate
                | Self::Milvus
                | Self::Pinecone
                | Self::Redis
        ) || self.is_managed()
    }

    /// A managed retrieval service: it ranks and owns its index, and the middleware sends the
    /// query text instead of a query embedding.
    pub fn is_managed(self) -> bool {
        matches!(self, Self::AzureAiSearch | Self::BedrockKb | Self::VertexAiSearch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum Preset {
    Openai,
    AzureOpenai,
    Ollama,
    Vllm,
    HfTgi,
    HfTei,
    Anthropic,
    GeminiApi,
    VertexAi,
    Cohere,
    Qdrant,
    Opensearch,
    Elasticsearch,
    Chroma,
    Weaviate,
    Milvus,
    Pinecone,
    Redis,
    AzureAiSearch,
    BedrockKb,
    VertexAiSearch,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    #[default]
    None,
    Bearer,
    ApiKeyHeader,
    /// `Authorization: Basic base64(secret)`, the secret being `user:password` (OpenSearch,
    /// Elasticsearch native users). Redis sends the same secret as `AUTH user password`.
    /// Search connections only.
    Basic,
    /// `Authorization: ApiKey <secret>`, the secret being Elasticsearch's encoded API key.
    /// Elasticsearch connections only.
    ApiKey,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    #[serde(default)]
    pub kind: AuthKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<SecretRef>,
    /// Header that carries the key for `api_key_header` (lowercase).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
}

/// The settings validated together. `id`, `display_name` and `enabled` sit beside them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub protocol: Protocol,
    pub preset: Option<Preset>,
    pub base_url: Option<String>,
    pub region: Option<String>,
    /// Sent as the `api-version` query parameter (Azure OpenAI's and Azure AI Search's dated
    /// APIs), or as Anthropic's `anthropic-version` header.
    pub api_version: Option<String>,
    pub auth: Auth,
    pub allow_private_network: bool,
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::validation(msg)
}

/// Header names an operator may not use for a key: hop-by-hop, framing, routing or proxy
/// headers would change how the request is framed, routed or authenticated.
const RESERVED_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "content-type",
    "content-encoding",
    "accept-encoding",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authorization",
    "proxy-authenticate",
    "authorization",
    "cookie",
    "te",
    "trailer",
    "upgrade",
    "expect",
    "http2-settings",
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
];

impl Settings {
    /// Fill preset defaults, then validate. Called on create and on every patch.
    pub fn normalize(&mut self) -> Result<(), ApiError> {
        if let Some(p) = self.preset {
            let r = presets::rules(p);
            if self.protocol != r.protocol {
                return Err(bad("this preset belongs to another protocol"));
            }
            if self.base_url.is_none() {
                self.base_url = r.default_base_url.map(str::to_owned);
            }
            if self.auth.kind == AuthKind::ApiKeyHeader && self.auth.header.is_none() {
                self.auth.header = r.default_header.map(str::to_owned);
            }
            if !r.auth.contains(&self.auth.kind) {
                return Err(bad("this preset does not accept that auth kind"));
            }
        }
        // Anthropic needs an `anthropic-version` header; it is stored here, with or without a
        // preset, so the adapter sends exactly what the connection shows.
        if self.protocol == Protocol::Anthropic && self.api_version.is_none() {
            self.api_version = Some(crate::model::anthropic::DEFAULT_VERSION.to_owned());
        }
        if self.protocol == Protocol::AzureAiSearch && self.api_version.is_none() {
            self.api_version = Some(crate::search::managed::azure::API_VERSION.to_owned());
        }
        self.validate_auth()?;
        let region_ok = |r: Option<&str>| r.is_some_and(crate::config::is_region);
        match self.protocol {
            // Signed with the host role's credentials (SigV4) at the region's
            // `bedrock-agent-runtime` endpoint, or at `base_url` (a VPC endpoint or a test double).
            Protocol::BedrockKb => {
                if !region_ok(self.region.as_deref()) {
                    return Err(bad("bedrock_kb needs a region"));
                }
                if self.api_version.is_some() || self.auth.kind != AuthKind::None {
                    return Err(bad(
                        "bedrock_kb takes a region and an optional base_url; credentials come from the host role",
                    ));
                }
                match self.base_url.as_deref() {
                    Some(raw) => {
                        egress::check_url(raw, self.allow_private_network, true).map_err(|e| bad(e.0))?;
                        // A loopback test double also needs `dev_fixture_providers`, checked by
                        // the caller (`Settings::check_deployment`) and at every search.
                        let region = self.region.as_deref().unwrap_or("");
                        crate::search::managed::bedrock::endpoint_ok(raw, region, true).map_err(bad)?;
                    }
                    None if self.allow_private_network => {
                        return Err(bad("bedrock_kb takes allow_private_network only with a base_url"));
                    }
                    None => {}
                }
            }
            Protocol::Bedrock => {
                if !region_ok(self.region.as_deref()) {
                    return Err(bad("bedrock needs a region"));
                }
                if self.base_url.is_some() || self.api_version.is_some() || self.auth.kind != AuthKind::None {
                    return Err(bad(
                        "bedrock takes a region only; credentials come from the host role",
                    ));
                }
                // Bedrock is always a paid AWS service; the private flag would only exempt pricing.
                if self.allow_private_network {
                    return Err(bad("bedrock does not take allow_private_network"));
                }
            }
            _ => {
                let raw = self
                    .base_url
                    .as_deref()
                    .ok_or_else(|| bad("base_url is required"))?;
                let credential = self.auth.kind != AuthKind::None;
                let check = if self.protocol == Protocol::Redis {
                    egress::check_redis_url
                } else {
                    egress::check_url
                };
                check(raw, self.allow_private_network, credential).map_err(|e| bad(e.0))?;
                if self.region.is_some() {
                    return Err(bad("region applies to bedrock and bedrock_kb only"));
                }
            }
        }
        let scheme = matches!(self.auth.kind, AuthKind::Basic | AuthKind::ApiKey);
        if scheme
            && !matches!(
                self.protocol,
                Protocol::Opensearch | Protocol::Elasticsearch | Protocol::Redis
            )
        {
            return Err(bad(
                "basic and api_key auth apply to opensearch, elasticsearch and redis connections only",
            ));
        }
        if self.auth.kind == AuthKind::ApiKey && self.protocol != Protocol::Elasticsearch {
            return Err(bad("api_key auth applies to elasticsearch connections only"));
        }
        if self.protocol == Protocol::Gemini && self.preset.is_none() {
            return Err(bad("gemini needs the gemini_api or vertex_ai preset"));
        }
        if self.api_version.is_some()
            && !matches!(
                self.protocol,
                Protocol::OpenaiCompatible | Protocol::Anthropic | Protocol::AzureAiSearch
            )
        {
            return Err(bad(
                "api_version applies to openai_compatible, anthropic and azure_ai_search only",
            ));
        }
        if let Some(v) = &self.api_version
            && (v.is_empty() || v.len() > 40 || !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        {
            return Err(bad("api_version must be 1-40 letters, digits or '-'"));
        }
        let base_url = self.base_url.as_deref().unwrap_or("");
        match self.preset {
            Some(Preset::AzureOpenai) => super::azure::check(base_url, self.api_version.as_deref())?,
            Some(Preset::VertexAi) => presets::check_vertex(base_url)?,
            _ => {}
        }
        match self.protocol {
            Protocol::AzureAiSearch => {
                presets::check_azure_search(base_url, self.api_version.as_deref().unwrap_or(""))?;
            }
            Protocol::VertexAiSearch => presets::check_vertex_search(base_url)?,
            _ => {}
        }
        Ok(())
    }

    /// Rules that depend on the server config, run after [`Settings::normalize`] on save: a
    /// loopback Bedrock Knowledge Bases endpoint needs `dev_fixture_providers`.
    pub fn check_deployment(&self, fixtures: bool) -> Result<(), ApiError> {
        if let (Protocol::BedrockKb, Some(raw)) = (self.protocol, self.base_url.as_deref()) {
            let region = self.region.as_deref().unwrap_or("");
            crate::search::managed::bedrock::endpoint_ok(raw, region, fixtures).map_err(bad)?;
        }
        Ok(())
    }

    fn validate_auth(&self) -> Result<(), ApiError> {
        let a = &self.auth;
        match a.kind {
            AuthKind::None if a.secret.is_some() || a.header.is_some() => {
                Err(bad("auth kind none takes no secret or header"))
            }
            AuthKind::None => Ok(()),
            AuthKind::Bearer if a.header.is_some() => Err(bad("bearer auth takes no header")),
            AuthKind::Bearer | AuthKind::Basic | AuthKind::ApiKey if a.header.is_some() => {
                Err(bad("this auth kind takes no header"))
            }
            _ if a.secret.is_none() => Err(bad("auth needs a secret reference (env:NAME or file:/path)")),
            AuthKind::Bearer | AuthKind::Basic | AuthKind::ApiKey => Ok(()),
            AuthKind::ApiKeyHeader => {
                let h = a.header.as_deref().unwrap_or("");
                let ok = !h.is_empty()
                    && h.len() <= 64
                    && h.chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                    && !RESERVED_HEADERS.contains(&h);
                if ok {
                    Ok(())
                } else {
                    Err(bad(
                        "api_key_header needs a lowercase header name that is not reserved",
                    ))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
