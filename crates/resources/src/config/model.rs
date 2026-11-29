use kernel::{ApiError, Kernel};
use serde::{Deserialize, Serialize};

use super::bad;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Bedrock,
    HttpFixture,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    /// Inline provider (the original form). Exactly one of `provider` and `connection` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    /// A connection id (`/admin/connections`): protocol, endpoint and credential live there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// Inline Bedrock region. Credentials come from the default chain (the instance role).
    #[serde(default)]
    pub region: Option<String>,
    /// Inline fixture base URL, operator-configured. Requests never supply destinations.
    #[serde(default)]
    pub endpoint: Option<String>,
    pub generate: Option<GenerateModel>,
    pub embed: Option<EmbedModel>,
    /// `model.decide`: a typed decision on the connection's generation endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decide: Option<crate::decide::DecideModel>,
    pub pricing: Option<Pricing>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateModel {
    pub model: String,
    /// Capability flags: the provider options this model accepts, by name
    /// (`capabilities::provider_options`). Checked against the connection preset on save.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_options: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbedModel {
    pub model: String,
    pub version: String,
    pub dimensions: u32,
}

/// Micro-dollars per million tokens.
/// Optional cache read, cache write, and reasoning rates default to the base input/output rates
/// when omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub input_micros_per_mtok: i64,
    pub output_micros_per_mtok: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_micros_per_mtok: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_micros_per_mtok: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_micros_per_mtok: Option<i64>,
}

impl Pricing {
    /// True when any cache or reasoning rate differs from its base input or output rate.
    pub fn has_specialized_rates(&self) -> bool {
        self.cache_read_micros_per_mtok
            .is_some_and(|r| r != self.input_micros_per_mtok)
            || self
                .cache_write_micros_per_mtok
                .is_some_and(|r| r != self.input_micros_per_mtok)
            || self
                .reasoning_micros_per_mtok
                .is_some_and(|r| r != self.output_micros_per_mtok)
    }
}

impl ModelConfig {
    /// Whether pricing charges for every token this resource can bill: input always, and output
    /// when it generates or decides. A zero price is unpriced, so it needs the same pricing
    /// exemption as no pricing (`connection::pricing_exempt`).
    pub fn priced(&self) -> bool {
        let outputs = self.generate.is_some() || self.decide.is_some();
        self.pricing
            .is_some_and(|p| p.input_micros_per_mtok > 0 && (p.output_micros_per_mtok > 0 || !outputs))
    }
}

/// An AWS region name as stored: 1-32 lowercase letters, digits or '-'. Checked on save and
/// again at admission (`connection::resolve`).
pub fn is_region(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub(super) fn validate_model(c: &ModelConfig) -> Result<(), ApiError> {
    if c.generate.is_none() && c.embed.is_none() && c.decide.is_none() {
        return Err(bad("a model resource needs generate, embed or decide"));
    }
    match (c.provider, &c.connection) {
        (None, Some(id)) => {
            // The connection's existence and capabilities are checked against the database
            // when the revision is saved (`connection::check_resource`).
            if !kernel::id::is_valid_id(id) {
                return Err(bad("connection must be a connection id"));
            }
            if c.region.is_some() || c.endpoint.is_some() {
                return Err(bad("a resource with a connection takes no region or endpoint"));
            }
        }
        (Some(_), Some(_)) | (None, None) => {
            return Err(bad(
                "a model resource needs exactly one of provider and connection",
            ));
        }
        (Some(ProviderKind::Bedrock), None) => {
            // Pricing is required when a revision is saved (`connection::check_resource`), not
            // here: stored revisions from before that rule must still load.
            if !c.region.as_deref().is_some_and(is_region) {
                return Err(bad("bedrock needs a region"));
            }
        }
        (Some(ProviderKind::HttpFixture), None) => {
            // Checked as a private network: local hosts pass, link-local and metadata never do.
            let endpoint = c
                .endpoint
                .as_deref()
                .ok_or_else(|| bad("http_fixture needs an endpoint URL"))?;
            crate::egress::check_url(endpoint, true, false).map_err(|e| bad(e.0))?;
        }
    }
    if let Some(e) = &c.embed
        && (!(1..=16_000).contains(&e.dimensions) || e.model.is_empty() || e.version.is_empty())
    {
        return Err(bad("embed needs model, version and dimensions 1..16000"));
    }
    if let Some(d) = &c.decide {
        d.check().map_err(bad)?;
    }
    if c.generate.as_ref().is_some_and(|g| g.model.is_empty()) {
        return Err(bad("generate needs a model"));
    }
    if c.provider.is_some()
        && c.generate
            .as_ref()
            .is_some_and(|g| !g.provider_options.is_empty())
    {
        return Err(bad(
            "generate.provider_options needs a connection; inline providers take none",
        ));
    }
    if c.pricing.is_some_and(|p| {
        p.input_micros_per_mtok < 0
            || p.output_micros_per_mtok < 0
            || p.cache_read_micros_per_mtok.is_some_and(|v| v < 0)
            || p.cache_write_micros_per_mtok.is_some_and(|v| v < 0)
            || p.reasoning_micros_per_mtok.is_some_and(|v| v < 0)
    }) {
        return Err(bad("pricing must not be negative"));
    }
    if c.timeout_secs == Some(0) {
        return Err(bad("timeout_secs must be positive"));
    }
    Ok(())
}

/// Effective model timeout: the revision's value capped by the deployment limit.
pub fn model_timeout(kernel: &Kernel, m: &ModelConfig) -> std::time::Duration {
    let cap = kernel.config.limits.model_timeout_secs;
    std::time::Duration::from_secs(m.timeout_secs.unwrap_or(cap).min(cap))
}
