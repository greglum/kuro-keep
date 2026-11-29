//! Configuration for OpenTelemetry GenAI OTLP/HTTP JSON trace and metric export.

use std::collections::BTreeMap;

use axum::http::header::HeaderName;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::secret::SecretRef;

fn default_service_name() -> String {
    "kurokeep".to_owned()
}
fn default_sample_ratio() -> f64 {
    1.0
}
fn default_interval_secs() -> u64 {
    10
}
fn default_timeout_secs() -> u64 {
    5
}
fn default_queue_size() -> usize {
    2048
}
fn default_batch_size() -> usize {
    256
}

/// Optional OTLP/HTTP JSON exporter configuration under `[telemetry]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelemetryConfig {
    /// Base OTLP/HTTP collector URL (e.g. `https://otel.example.com`). `/v1/traces` and `/v1/metrics`
    /// are appended automatically. `None` disables OTLP export.
    pub endpoint: Option<String>,
    pub service_name: String,
    /// Extra HTTP headers sent to the collector (resolved via `file:` / `env:` SecretRef).
    pub headers: BTreeMap<String, SecretRef>,
    /// Non-sensitive key-value resource attributes attached to every batch.
    pub resource_attributes: BTreeMap<String, String>,
    pub sample_ratio: f64,
    pub respect_parent_sampling: bool,
    pub export_interval_secs: u64,
    pub export_timeout_secs: u64,
    pub max_queue_size: usize,
    pub max_batch_size: usize,
    /// Allow private/loopback collector hosts and plain `http://` schemes (for local dev/sidecars).
    pub allow_private_endpoint: bool,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            service_name: default_service_name(),
            headers: BTreeMap::new(),
            resource_attributes: BTreeMap::new(),
            sample_ratio: default_sample_ratio(),
            respect_parent_sampling: false,
            export_interval_secs: default_interval_secs(),
            export_timeout_secs: default_timeout_secs(),
            max_queue_size: default_queue_size(),
            max_batch_size: default_batch_size(),
            allow_private_endpoint: false,
        }
    }
}

impl TelemetryConfig {
    pub fn is_enabled(&self) -> bool {
        self.endpoint.is_some()
    }

    pub fn validate(&self, dev_insecure_cookies: bool) -> Result<(), String> {
        if !self.sample_ratio.is_finite() || !(0.0..=1.0).contains(&self.sample_ratio) {
            return Err("telemetry.sample_ratio must be finite and between 0.0 and 1.0".into());
        }
        if !(1..=300).contains(&self.export_interval_secs) {
            return Err("telemetry.export_interval_secs must be between 1 and 300".into());
        }
        if !(1..=60).contains(&self.export_timeout_secs) {
            return Err("telemetry.export_timeout_secs must be between 1 and 60".into());
        }
        if !(64..=65536).contains(&self.max_queue_size) {
            return Err("telemetry.max_queue_size must be between 64 and 65536".into());
        }
        if !(1..=2048).contains(&self.max_batch_size) {
            return Err("telemetry.max_batch_size must be between 1 and 2048".into());
        }
        if self.service_name.trim().is_empty()
            || self.service_name.chars().count() > 128
            || self.service_name.chars().any(char::is_control)
        {
            return Err("telemetry.service_name must be 1..=128 non-control characters".into());
        }
        if self.headers.len() > 16 {
            return Err("telemetry.headers allows at most 16 headers".into());
        }
        for name in self.headers.keys() {
            if name.is_empty() || name.len() > 128 || HeaderName::from_bytes(name.as_bytes()).is_err() {
                return Err(format!("telemetry.headers contains invalid header name '{name}'"));
            }
        }
        if self.resource_attributes.len() > 32 {
            return Err("telemetry.resource_attributes allows at most 32 attributes".into());
        }
        for (k, v) in &self.resource_attributes {
            if k.trim().is_empty()
                || k.chars().count() > 128
                || k.chars().any(char::is_control)
                || v.chars().count() > 512
                || v.chars().any(char::is_control)
            {
                return Err(format!("telemetry.resource_attributes has invalid entry '{k}'"));
            }
        }
        if let Some(ep) = &self.endpoint {
            let url = Url::parse(ep).map_err(|e| format!("telemetry.endpoint is invalid URL: {e}"))?;
            match url.scheme() {
                "https" => {}
                "http" if self.allow_private_endpoint || dev_insecure_cookies => {
                    if !self.headers.is_empty() && !is_loopback_literal(&url) {
                        return Err(
                            "telemetry.endpoint with headers requires https (or http only to a loopback IP literal)"
                                .into(),
                        );
                    }
                }
                "http" => {
                    return Err(
                        "telemetry.endpoint requires https unless telemetry.allow_private_endpoint or dev_insecure_cookies is true".into(),
                    );
                }
                other => {
                    return Err(format!(
                        "telemetry.endpoint scheme '{other}' is unsupported; use https or http"
                    ));
                }
            }
            if url.host_str().is_none_or(str::is_empty) {
                return Err("telemetry.endpoint must include a host".into());
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err("telemetry.endpoint must not embed credentials".into());
            }
            if url.query().is_some() || url.fragment().is_some() {
                return Err("telemetry.endpoint must not contain query parameters or fragments".into());
            }
        }
        Ok(())
    }
}

fn is_loopback_literal(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(v4)) => v4.is_loopback(),
        Some(url::Host::Ipv6(v6)) => v6.to_canonical().is_loopback(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_valid_https_config_pass() {
        let mut cfg = TelemetryConfig::default();
        assert!(!cfg.is_enabled());
        assert!(cfg.validate(false).is_ok());

        cfg.endpoint = Some("https://otel.example.com/otlp".into());
        cfg.headers
            .insert("authorization".into(), SecretRef::Env("OTEL_TOKEN".into()));
        cfg.resource_attributes
            .insert("deployment.environment.name".into(), "production".into());
        assert!(cfg.validate(false).is_ok());
    }

    #[test]
    fn invalid_scheme_sample_ratio_and_header_names_fail_closed() {
        let cfg = TelemetryConfig {
            endpoint: Some("http://127.0.0.1:4318".into()),
            ..TelemetryConfig::default()
        };
        assert!(cfg.validate(false).is_err());
        assert!(cfg.validate(true).is_ok());

        let priv_cfg = TelemetryConfig {
            endpoint: Some("http://collector.internal:4318".into()),
            allow_private_endpoint: true,
            ..TelemetryConfig::default()
        };
        assert!(priv_cfg.validate(false).is_ok());

        let bad_ratio = TelemetryConfig {
            sample_ratio: 1.5,
            ..TelemetryConfig::default()
        };
        assert!(bad_ratio.validate(false).is_err());

        let mut bad_hdr = TelemetryConfig::default();
        bad_hdr
            .headers
            .insert("bad header name".into(), SecretRef::Env("X".into()));
        assert!(bad_hdr.validate(false).is_err());

        let mut priv_http_hdr = TelemetryConfig {
            endpoint: Some("http://collector.internal:4318".into()),
            allow_private_endpoint: true,
            ..TelemetryConfig::default()
        };
        priv_http_hdr
            .headers
            .insert("authorization".into(), SecretRef::Env("OTEL_TOKEN".into()));
        assert!(priv_http_hdr.validate(false).is_err());
        assert!(priv_http_hdr.validate(true).is_err());

        priv_http_hdr.endpoint = Some("http://127.0.0.1:4318".into());
        assert!(priv_http_hdr.validate(false).is_ok());
    }
}
