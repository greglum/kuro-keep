//! Connection settings and their validation: protocol, preset, endpoint, region and auth.
//! Presets supply defaults and checks for the OpenAI-compatible protocol; they never change
//! how the adapter speaks.

use kernel::{ApiError, secret::SecretRef};
use serde::{Deserialize, Serialize};

use crate::egress;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum Protocol {
    OpenaiCompatible,
    Bedrock,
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
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    #[default]
    None,
    Bearer,
    ApiKeyHeader,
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
    /// Sent as the `api-version` query parameter (Azure OpenAI's dated API).
    pub api_version: Option<String>,
    pub auth: Auth,
    pub allow_private_network: bool,
}

/// What a preset adds to the OpenAI-compatible protocol. Vendor names appear only here.
struct PresetRules {
    default_base_url: Option<&'static str>,
    auth: &'static [AuthKind],
    default_header: Option<&'static str>,
    generate: bool,
    embed: bool,
    /// The embeddings endpoint accepts `dimensions`.
    sends_dimensions: bool,
    /// Chat completions take `max_completion_tokens`; reasoning models refuse `max_tokens`.
    completion_tokens: bool,
}

fn rules(p: Preset) -> PresetRules {
    use AuthKind::*;
    let any: &'static [AuthKind] = &[None, Bearer, ApiKeyHeader];
    let base = PresetRules {
        default_base_url: Option::None,
        auth: any,
        default_header: Option::None,
        generate: true,
        embed: true,
        sends_dimensions: false,
        completion_tokens: false,
    };
    match p {
        Preset::Openai => PresetRules {
            default_base_url: Some("https://api.openai.com/v1"),
            auth: &[Bearer],
            sends_dimensions: true,
            completion_tokens: true,
            ..base
        },
        Preset::AzureOpenai => PresetRules {
            auth: &[ApiKeyHeader, Bearer],
            default_header: Some("api-key"),
            sends_dimensions: true,
            completion_tokens: true,
            ..base
        },
        Preset::Ollama => PresetRules {
            default_base_url: Some("http://127.0.0.1:11434/v1"),
            ..base
        },
        Preset::Vllm => base,
        Preset::HfTgi => PresetRules { embed: false, ..base },
        Preset::HfTei => PresetRules {
            generate: false,
            ..base
        },
    }
}

/// Whether the preset's embeddings endpoint accepts `dimensions`.
pub fn sends_dimensions(preset: Option<Preset>) -> bool {
    preset.is_some_and(|p| rules(p).sends_dimensions)
}

/// Whether the preset's chat endpoint takes `max_completion_tokens` instead of `max_tokens`.
pub fn completion_tokens(preset: Option<Preset>) -> bool {
    preset.is_some_and(|p| rules(p).completion_tokens)
}

/// Whether a connection can serve a capability: every protocol serves both model capabilities,
/// and a preset may narrow them.
pub fn supports(preset: Option<Preset>, capability: &str) -> bool {
    let rules = preset.map(rules);
    match capability {
        "model.generate" => rules.is_none_or(|r| r.generate),
        "model.embed" => rules.is_none_or(|r| r.embed),
        _ => false,
    }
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
            if self.protocol != Protocol::OpenaiCompatible {
                return Err(bad("presets apply to the openai_compatible protocol only"));
            }
            let r = rules(p);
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
        self.validate_auth()?;
        match self.protocol {
            Protocol::Bedrock => {
                let region = self.region.as_deref().unwrap_or("");
                let ok = !region.is_empty()
                    && region.len() <= 32
                    && region
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
                if !ok {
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
            Protocol::OpenaiCompatible => {
                let raw = self
                    .base_url
                    .as_deref()
                    .ok_or_else(|| bad("base_url is required"))?;
                egress::check_url(raw, self.allow_private_network).map_err(|e| bad(e.0))?;
                if self.region.is_some() {
                    return Err(bad("region applies to bedrock only"));
                }
            }
        }
        if let Some(v) = &self.api_version
            && (v.is_empty() || v.len() > 40 || !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        {
            return Err(bad("api_version must be 1-40 letters, digits or '-'"));
        }
        if self.preset == Some(Preset::AzureOpenai) {
            super::azure::check(
                self.base_url.as_deref().unwrap_or(""),
                self.api_version.as_deref(),
            )?;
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
            AuthKind::Bearer | AuthKind::ApiKeyHeader if a.secret.is_none() => {
                Err(bad("auth needs a secret reference (env:NAME or file:/path)"))
            }
            AuthKind::Bearer => Ok(()),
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
mod tests {
    use super::*;

    fn openai(preset: Option<Preset>, auth: Auth) -> Settings {
        Settings {
            protocol: Protocol::OpenaiCompatible,
            preset,
            base_url: None,
            region: None,
            api_version: None,
            auth,
            allow_private_network: false,
        }
    }

    fn secret() -> Option<SecretRef> {
        SecretRef::try_from("env:TEST_KEY".to_owned()).ok()
    }

    #[test]
    fn presets_fill_defaults_and_check_auth() {
        let mut s = openai(
            Some(Preset::Openai),
            Auth {
                kind: AuthKind::Bearer,
                secret: secret(),
                header: None,
            },
        );
        s.normalize().expect("openai preset");
        assert_eq!(s.base_url.as_deref(), Some("https://api.openai.com/v1"));

        let mut s = openai(Some(Preset::Openai), Auth::default());
        assert!(s.normalize().is_err(), "openai needs bearer");

        let mut s = openai(
            Some(Preset::AzureOpenai),
            Auth {
                kind: AuthKind::ApiKeyHeader,
                secret: secret(),
                header: None,
            },
        );
        s.base_url = Some("https://example.openai.azure.com/openai/deployments/d".into());
        assert!(
            s.normalize().is_err(),
            "a deployment URL needs a dated api_version"
        );
        s.api_version = Some("2024-10-21".into());
        s.normalize().expect("azure preset");
        assert_eq!(s.auth.header.as_deref(), Some("api-key"));
        s.api_version = Some("v1".into());
        assert!(s.normalize().is_err(), "v1 is not a dated version");
        s.base_url = Some("https://example.openai.azure.com/openai/v1".into());
        assert!(s.normalize().is_ok(), "the v1 path takes v1");
        for v in ["2024-10-21", "2025-04-01-preview"] {
            s.api_version = Some(v.into());
            assert!(s.normalize().is_err(), "the v1 path refuses {v}");
        }
        s.api_version = None;
        s.normalize().expect("the v1 path without a version");

        // Ollama defaults to a loopback URL, which needs the private-network flag.
        let mut s = openai(Some(Preset::Ollama), Auth::default());
        assert!(s.normalize().is_err());
        s.allow_private_network = true;
        s.normalize().expect("ollama with the flag");
    }

    #[test]
    fn auth_and_protocol_fields_are_checked() {
        let mut s = openai(
            None,
            Auth {
                kind: AuthKind::Bearer,
                secret: None,
                header: None,
            },
        );
        s.base_url = Some("https://llm.example.com/v1".into());
        assert!(s.normalize().is_err(), "bearer without a secret");
        for reserved in [
            "host",
            "proxy-authorization",
            "keep-alive",
            "expect",
            "trailer",
            "http2-settings",
        ] {
            s.auth = Auth {
                kind: AuthKind::ApiKeyHeader,
                secret: secret(),
                header: Some(reserved.into()),
            };
            assert!(s.normalize().is_err(), "reserved header {reserved}");
        }
        s.auth.header = Some("x-api-key".into());
        s.normalize().expect("custom header");
        s.region = Some("us-west-2".into());
        assert!(s.normalize().is_err(), "region on openai_compatible");

        let mut b = openai(None, Auth::default());
        b.protocol = Protocol::Bedrock;
        assert!(b.normalize().is_err(), "bedrock without a region");
        b.region = Some("us-west-2".into());
        b.normalize().expect("bedrock");
        b.allow_private_network = true;
        assert!(b.normalize().is_err(), "bedrock is never private");
        b.allow_private_network = false;
        b.preset = Some(Preset::Vllm);
        assert!(b.normalize().is_err(), "preset on bedrock");
    }

    #[test]
    fn presets_narrow_capabilities() {
        assert!(supports(None, "model.generate") && supports(None, "model.embed"));
        assert!(!supports(Some(Preset::HfTei), "model.generate"));
        assert!(!supports(Some(Preset::HfTgi), "model.embed"));
        assert!(!supports(None, "sql.query"));
    }
}
