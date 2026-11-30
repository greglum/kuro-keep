//! Deployment configuration. Loaded once from TOML; every bound is finite and validated before
//! the server listens. Secrets appear only as references (see `secret.rs`).

use std::{net::SocketAddr, path::PathBuf};

use ipnet::IpNet;
use serde::Deserialize;

use crate::secret::SecretRef;
pub use crate::telemetry_config::TelemetryConfig;

mod limits;
pub use limits::*;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    /// Control database URL reference. Resource roles use separate references.
    pub database_url: SecretRef,
    pub artifacts_dir: PathBuf,
    pub staging_dir: PathBuf,
    /// Built console files served on the management origin.
    pub console_dir: PathBuf,
    #[serde(default = "default_base_path")]
    pub console_base_path: String,
    /// The only directory whose files a connection may use as a credential (`file:` refs).
    /// Connections reach operator-chosen hosts, so their secrets are scoped away from the
    /// control database and OIDC secrets. Environment refs must be `env:KUROKEEP_CONN_*`
    /// (with legacy `env:KUROGATE_CONN_*` / `env:MW_CONN_*` compatibility aliases).
    #[serde(default = "default_connection_secrets_dir")]
    pub connection_secrets_dir: PathBuf,
    pub origins: Vec<OriginConfig>,
    #[serde(default)]
    pub trusted_proxies: Vec<IpNet>,
    pub oidc: OidcConfig,
    /// Allows non-Secure cookies; refused unless every origin is a local development host.
    #[serde(default)]
    pub dev_insecure_cookies: bool,
    /// Allows the inline `http_fixture` model provider (deterministic test fixture). Refused
    /// unless every origin is a local development host; checked again at every admission.
    #[serde(default)]
    pub dev_fixture_providers: bool,
    /// Allows SQL resources with `engine = "sqlserver"`, refused on save and at use without it.
    /// The SQL Server adapter has never run against a live server (docs/SQL.md); keep this off in
    /// production configs.
    #[serde(default)]
    pub experimental_sqlserver: bool,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub bootstrap_operators: Vec<PrincipalId>,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginConfig {
    /// Host without port, lowercase, as the TLS proxy forwards it.
    pub host: String,
    pub kind: OriginKind,
    /// Required for `app` origins.
    pub app: Option<String>,
    /// External scheme and port as the browser sees them, e.g. `https://console.example.test`.
    pub public_url: String,
    /// Whether this origin serves the sign-in routes. Unset means on for the management origin
    /// and off for app origins, so an app with no registered OIDC callback cannot start flows
    /// that never complete. Preview origins never have login.
    #[serde(default)]
    pub login: Option<bool>,
}

impl OriginConfig {
    pub fn login_enabled(&self) -> bool {
        self.login.unwrap_or(self.kind == OriginKind::Management)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    Management,
    App,
    Preview,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Option<SecretRef>,
    #[serde(default = "default_scopes")]
    pub scopes: Vec<String>,
    /// Optional RP-initiated logout endpoint; when set it overrides the discovered one.
    pub end_session_endpoint: Option<String>,
    /// Optional ID-token claim holding an array of pre-created group IDs to sync on sign-in.
    /// Synced memberships are tagged `source = 'oidc'`; unknown claims are ignored and never
    /// create groups or grant operator privileges.
    #[serde(default)]
    pub groups_claim: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PrincipalId {
    pub issuer: String,
    pub subject: String,
}

fn default_base_path() -> String {
    "/".into()
}

fn default_connection_secrets_dir() -> PathBuf {
    "/etc/middleware/connections".into()
}

fn default_scopes() -> Vec<String> {
    vec!["openid".into(), "email".into()]
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config: {0}")]
    Read(#[from] std::io::Error),
    #[error("invalid config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid config: {0}")]
    Invalid(String),
}

impl Config {
    pub fn load(path: &std::path::Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)?;
        let config: Config = toml::from_str(&text)?;
        config.validate()?;
        Ok(config)
    }

    pub fn origin(&self, host: &str) -> Option<&OriginConfig> {
        self.origins.iter().find(|o| o.host == host)
    }

    pub fn resolve_origin_host<'a>(&'a self, host: &'a str) -> Option<(&'a OriginConfig, Option<&'a str>)> {
        if let Some(exact) = self.origin(host) {
            return Some((exact, None));
        }
        let (label, parent) = host.split_once('.')?;
        if !is_preview_label(label) {
            return None;
        }
        self.origins
            .iter()
            .find(|o| o.kind == OriginKind::Preview && o.host == parent)
            .map(|o| (o, Some(label)))
    }

    pub fn management_origin(&self) -> &OriginConfig {
        self.origins
            .iter()
            .find(|o| o.kind == OriginKind::Management)
            .expect("validate() guarantees exactly one management origin")
    }

    pub fn secure_cookies(&self) -> bool {
        !self.dev_insecure_cookies
    }

    /// `secure_name` (a `__Host-` cookie name), without the prefix when cookies are not Secure.
    pub fn cookie_name(&self, secure_name: &'static str) -> &'static str {
        if self.secure_cookies() {
            secure_name
        } else {
            secure_name.trim_start_matches("__Host-")
        }
    }

    /// Refuse development-only bypass flags when `env` names a production runtime.
    pub fn validate_runtime_env(&self, env: Option<&str>) -> Result<(), ConfigError> {
        let is_prod = env.is_some_and(|raw| {
            let normalized = raw.trim();
            normalized.eq_ignore_ascii_case("prod") || normalized.eq_ignore_ascii_case("production")
        });
        if !is_prod {
            return Ok(());
        }
        if self.dev_insecure_cookies {
            return Err(ConfigError::Invalid(
                "dev_insecure_cookies cannot be enabled in production runtime env".into(),
            ));
        }
        if self.dev_fixture_providers {
            return Err(ConfigError::Invalid(
                "dev_fixture_providers cannot be enabled in production runtime env".into(),
            ));
        }
        Ok(())
    }
}

/// `scheme://host[:port]` with an optional trailing `/`, where the host equals `host` and the
/// serialized origin reproduces the input exactly (so no default port, case or path tricks).
fn is_bare_origin(public_url: &str, host: &str) -> bool {
    let trimmed = public_url.strip_suffix('/').unwrap_or(public_url);
    let Ok(url) = url::Url::parse(public_url) else {
        return false;
    };
    url.host_str() == Some(host)
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.origin().ascii_serialization() == trimmed
}

pub fn is_preview_label(label: &str) -> bool {
    label.len() == 35
        && label.starts_with("pv-")
        && label[3..].bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_local_host(host: &str) -> bool {
    host == "localhost" || host == "127.0.0.1" || host.ends_with(".localhost")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> Config {
        toml::from_str(
            r#"
            listen = "127.0.0.1:8080"
            database_url = "env:KUROGATE_DATABASE_URL"
            artifacts_dir = "/tmp/artifacts"
            staging_dir = "/tmp/staging"
            console_dir = "/tmp/console"
            [oidc]
            issuer = "https://issuer.example.test"
            client_id = "kurogate"
            [[origins]]
            host = "console.localhost"
            kind = "management"
            public_url = "https://console.localhost"
            "#,
        )
        .expect("sample config")
    }

    #[test]
    fn runtime_env_validation_blocks_dev_flags_in_production() {
        let mut cfg = sample_config();
        assert!(cfg.validate_runtime_env(Some("prod")).is_ok());
        assert!(cfg.validate_runtime_env(Some("PRODUCTION")).is_ok());

        cfg.dev_insecure_cookies = true;
        for ok in [None, Some("dev"), Some("staging")] {
            assert!(cfg.validate_runtime_env(ok).is_ok(), "{ok:?}");
        }
        for bad in ["prod", "  Production "] {
            assert!(cfg.validate_runtime_env(Some(bad)).is_err(), "{bad}");
        }

        cfg.dev_insecure_cookies = false;
        cfg.dev_fixture_providers = true;
        assert!(cfg.validate_runtime_env(Some("dev")).is_ok());
        assert!(cfg.validate_runtime_env(Some("PROD")).is_err());
        assert!(cfg.validate_runtime_env(Some("production")).is_err());
    }
}

#[cfg(test)]
#[path = "config_preview_tests.rs"]
mod preview_tests;
