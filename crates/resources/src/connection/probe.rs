use std::{
    path::Path,
    time::{Duration, Instant},
};

use serde::Serialize;
use utoipa::ToSchema;

use super::{AuthKind, Protocol, Row, Settings, secrets};
use crate::{egress, model::http_client, search::resp};

const DEADLINE: Duration = Duration::from_secs(5);
pub(crate) const MAX_CONCURRENT: usize = 8;

#[derive(Serialize, ToSchema)]
pub struct ConnectionTestResponse {
    id: String,
    pub(crate) ok: bool,
    /// True when the configured secret resolved or no secret reference is required.
    pub(crate) secret_resolved: bool,
    pub(crate) latency_ms: u64,
    detail: String,
}

pub(crate) async fn test(row: Row, dir: &Path, fixtures: bool) -> ConnectionTestResponse {
    let start = Instant::now();
    let mut settings = row.settings();
    let mut secret_resolved = settings.auth.kind == AuthKind::None;
    let outcome = tokio::time::timeout(DEADLINE, async {
        if let Some(secret) = &settings.auth.secret {
            secret_resolved = secrets::resolve(secret, dir).await.is_ok();
        }
        settings
            .normalize()
            .and_then(|()| settings.check_deployment(fixtures))
            .map_err(|_| "Connection settings failed validation or egress policy.")?;
        reachability(&settings).await
    })
    .await
    .unwrap_or(Err("Connection test timed out."));
    let ok = outcome.is_ok() && secret_resolved;
    let mut detail = outcome.unwrap_or_else(str::to_owned);
    if !secret_resolved {
        detail.push_str(" The configured credential could not be resolved.");
    }
    ConnectionTestResponse {
        id: row.id,
        ok,
        secret_resolved,
        latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        detail,
    }
}

async fn reachability(settings: &Settings) -> Result<String, &'static str> {
    let reach = egress::Reach {
        allow_private: settings.allow_private_network,
        private_only: false,
    };
    let credential = settings.auth.kind != AuthKind::None || settings.protocol == Protocol::BedrockKb;
    let regional;
    let raw = match &settings.base_url {
        Some(url) => url.as_str(),
        None => {
            let service = match settings.protocol {
                Protocol::Bedrock => "bedrock-runtime",
                Protocol::BedrockKb => "bedrock-agent-runtime",
                _ => return Err("Connection has no endpoint."),
            };
            let region = settings.region.as_deref().ok_or("Connection has no region.")?;
            let suffix = if region.starts_with("cn-") {
                "amazonaws.com.cn"
            } else {
                "amazonaws.com"
            };
            regional = format!("https://{service}.{region}.{suffix}");
            &regional
        }
    };
    let blocked = |_| "Connection endpoint was refused by egress policy.";
    if settings.protocol == Protocol::Redis {
        egress::check_redis_url(raw, reach.allow_private, credential).map_err(blocked)?;
        resp::connect(raw, reach, 0).await?;
        return Ok("Redis endpoint is reachable.".into());
    }
    let url = egress::check_url(raw, reach.allow_private, credential).map_err(blocked)?;
    let client = http_client(DEADLINE, reach).map_err(|_| "Could not initialize the probe.")?;
    // A response to HEAD proves reachability, including when auth or a different method is
    // required. The probe sends no credential and never reads the response body.
    let response = client
        .head(url)
        .send()
        .await
        .map_err(|_| "Connection failed or was refused by egress policy.")?;
    Ok(format!(
        "Endpoint is reachable (HTTP {}).",
        response.status().as_u16()
    ))
}
