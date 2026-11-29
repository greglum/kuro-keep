//! Deployment configuration. Loaded once from TOML; every bound is finite and validated before
//! the server listens. Secrets appear only as references (see `secret.rs`).

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use ipnet::IpNet;
use serde::Deserialize;

use crate::secret::SecretRef;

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
    /// control database and OIDC secrets. Environment refs must be `env:MW_CONN_*`.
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

/// Finite development defaults. Production values are configuration, not promises.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub request_body_bytes: u64,
    pub request_timeout_secs: u64,
    /// Sign-in starts per client (IPv4 address or IPv6 /64) at once, then one per
    /// [`LOGIN_START_REFILL_SECS`]. Each start holds a login flow row until it expires, so this keeps
    /// one client from filling the per-host flow ceiling and locking operators out.
    pub login_starts_burst: u32,
    pub upload_compressed_bytes: u64,
    pub upload_unpacked_bytes: u64,
    pub upload_max_files: usize,
    pub sql_max_rows: u32,
    pub sql_max_bytes: u64,
    pub sql_timeout_ms: u64,
    pub vector_max_matches: u32,
    pub model_max_input_chars: usize,
    pub model_max_output_tokens: u32,
    pub model_timeout_secs: u64,
    pub model_max_concurrency: usize,
    pub model_queue_depth: usize,
    /// Connections per SQL or vector resource pool.
    pub resource_pool_max: u32,
    /// SQL and vector pools kept at once across every resource; the least recently used closes
    /// first. With `resource_pool_max`, this bounds the connections resources hold.
    pub resource_pools_max: usize,
    pub resource_pool_acquire_secs: u64,
    pub idempotency_window_secs: u64,
    pub idempotency_future_skew_secs: u64,
    pub retention_days: u32,
    pub retention_batch: u32,
    pub min_free_disk_bytes: u64,
    pub shutdown_grace_secs: u64,
    pub public_egress_budget_bytes: u64,
    /// Deployment-wide model spend per calendar month (UTC), in micro-dollars: every app's
    /// settled cost plus open and unresolved cost holds, checked at reservation with the app's
    /// own allowance. `None` leaves only the per-app allowances.
    pub model_monthly_cost_micros: Option<u64>,
    /// How long one model stream event may wait on a full client buffer before the stream is
    /// cancelled. Not configurable (`skip` keeps it out of the TOML); tests shorten it.
    #[serde(skip)]
    pub stream_stall: Duration,
}

/// Limits no deployment tunes, fixed rather than read from `[limits]`. In-flight requests past
/// this get `503 overloaded`.
pub const MAX_CONCURRENT_REQUESTS: usize = 256;
pub const SESSION_TTL_SECS: u64 = 8 * 3600;
pub const LOGIN_FLOW_TTL_SECS: u64 = 600;
pub const LOGIN_START_REFILL_SECS: u64 = 120;
pub const UPLOAD_MAX_PATH_LEN: usize = 512;
/// Most messages in one generate request or inputs in one embed request.
pub const MODEL_MAX_ITEMS: usize = 64;

impl Default for Limits {
    fn default() -> Self {
        Self {
            request_body_bytes: 1 << 20,
            request_timeout_secs: 30,
            login_starts_burst: 5,
            upload_compressed_bytes: 1 << 30,
            upload_unpacked_bytes: 3 << 30,
            upload_max_files: 25_000,
            sql_max_rows: 500,
            sql_max_bytes: 1 << 20,
            sql_timeout_ms: 2_000,
            vector_max_matches: 20,
            model_max_input_chars: 32_000,
            model_max_output_tokens: 1_024,
            // Below request_timeout_secs: embed and search wait for the provider inside the
            // request timeout. Generate streams, so only its headers are under that timeout.
            model_timeout_secs: 25,
            model_max_concurrency: 4,
            model_queue_depth: 16,
            resource_pool_max: 4,
            resource_pools_max: 8,
            resource_pool_acquire_secs: 5,
            idempotency_window_secs: 24 * 3600,
            idempotency_future_skew_secs: 60,
            retention_days: 30,
            retention_batch: 1_000,
            min_free_disk_bytes: 2 << 30,
            shutdown_grace_secs: 20,
            public_egress_budget_bytes: 300 << 30,
            model_monthly_cost_micros: None,
            stream_stall: Duration::from_secs(2),
        }
    }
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

    pub fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |m: String| Err(ConfigError::Invalid(m));
        let management = self.origins.iter().filter(|o| o.kind == OriginKind::Management);
        if management.count() != 1 {
            return invalid("exactly one management origin is required".into());
        }
        let mut hosts = std::collections::HashSet::new();
        for o in &self.origins {
            if o.host.is_empty() || o.host != o.host.to_ascii_lowercase() || o.host.contains(':') {
                return invalid(format!("origin host {:?} must be lowercase without port", o.host));
            }
            if !hosts.insert(o.host.as_str()) {
                return invalid(format!("origin host {:?} is listed twice", o.host));
            }
            match (o.kind, &o.app) {
                (OriginKind::App, None) => return invalid(format!("app origin {} needs `app`", o.host)),
                (OriginKind::Management | OriginKind::Preview, Some(_)) => {
                    return invalid(format!("origin {} cannot name an app", o.host));
                }
                _ => {}
            }
            match (o.kind, o.login) {
                (OriginKind::Management, Some(false)) => {
                    return invalid(format!("management origin {} cannot disable login", o.host));
                }
                (OriginKind::Preview, Some(true)) => {
                    return invalid(format!("preview origin {} cannot enable login", o.host));
                }
                _ => {}
            }
            let secure = o.public_url.starts_with("https://");
            let local_http = self.dev_insecure_cookies && o.public_url.starts_with("http://");
            if !secure && !local_http {
                return invalid(format!("origin {} public_url must be https", o.host));
            }
            if !is_bare_origin(&o.public_url, &o.host) {
                return invalid(format!(
                    "origin {} public_url must be a bare origin: scheme, lowercase host equal to {}, \
                     optional non-default port, no path, query, fragment or credentials",
                    o.host, o.host
                ));
            }
        }
        if self.dev_insecure_cookies && !self.origins.iter().all(|o| is_local_host(&o.host)) {
            return invalid("dev_insecure_cookies is only allowed when every origin is local".into());
        }
        if self.dev_fixture_providers && !self.origins.iter().all(|o| is_local_host(&o.host)) {
            return invalid("dev_fixture_providers is only allowed when every origin is local".into());
        }
        let preview_count = self
            .origins
            .iter()
            .filter(|o| o.kind == OriginKind::Preview)
            .count();
        if preview_count > 1 {
            return invalid("at most one preview origin is allowed".into());
        }
        if let Some(preview) = self.origins.iter().find(|o| o.kind == OriginKind::Preview) {
            if preview.host.parse::<std::net::IpAddr>().is_ok() {
                return invalid(format!(
                    "preview origin {} must be a hostname, not an IP address",
                    preview.host
                ));
            }
            if preview.host.len() + 36 > 253 {
                return invalid(format!(
                    "preview origin {} leaves too little room for preview subdomains",
                    preview.host
                ));
            }
            let suffix = format!(".{}", preview.host);
            for o in &self.origins {
                if o.kind != OriginKind::Preview && o.host.ends_with(&suffix) {
                    return invalid(format!(
                        "origin {} overlaps preview subdomain namespace *.{}",
                        o.host, preview.host
                    ));
                }
            }
        }
        if !self.console_base_path.starts_with('/') || !self.console_base_path.ends_with('/') {
            return invalid("console_base_path must start and end with '/'".into());
        }
        if !self.connection_secrets_dir.is_absolute() {
            return invalid("connection_secrets_dir must be an absolute path".into());
        }
        let local_issuer = self.dev_insecure_cookies && self.oidc.issuer.starts_with("http://");
        if !self.oidc.issuer.starts_with("https://") && !local_issuer {
            return invalid("oidc.issuer must be https".into());
        }
        if let Some(claim) = &self.oidc.groups_claim {
            const RESERVED_OIDC_CLAIMS: &[&str] = &[
                "sub", "iss", "aud", "exp", "iat", "nbf", "jti", "nonce", "azp", "email", "name",
            ];
            let valid = (1..=64).contains(&claim.len())
                && claim.bytes().all(|b| b.is_ascii_graphic())
                && !RESERVED_OIDC_CLAIMS.contains(&claim.as_str());
            if !valid {
                return invalid(
                    "oidc.groups_claim must be 1-64 printable ASCII characters without spaces and not a reserved OIDC claim"
                        .into(),
                );
            }
        }
        let l = &self.limits;
        let positive = [
            l.request_body_bytes,
            l.request_timeout_secs,
            u64::from(l.login_starts_burst),
            l.upload_compressed_bytes,
            l.upload_unpacked_bytes,
            l.upload_max_files as u64,
            u64::from(l.sql_max_rows),
            l.sql_max_bytes,
            l.sql_timeout_ms,
            u64::from(l.vector_max_matches),
            l.model_max_input_chars as u64,
            u64::from(l.model_max_output_tokens),
            l.model_timeout_secs,
            l.model_max_concurrency as u64,
            l.model_queue_depth as u64,
            u64::from(l.resource_pool_max),
            l.resource_pools_max as u64,
            l.resource_pool_acquire_secs,
            l.idempotency_window_secs,
            u64::from(l.retention_days),
            u64::from(l.retention_batch),
            l.shutdown_grace_secs,
            l.public_egress_budget_bytes,
        ];
        if positive.contains(&0) {
            return invalid("every limit must be positive and finite".into());
        }
        if l.model_timeout_secs >= l.request_timeout_secs {
            return invalid("model_timeout_secs must be below request_timeout_secs".into());
        }
        Ok(())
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
