//! Connections: the protocol, endpoint, region and credential reference a model resource uses.
//! Resources are grouped by capability; the vendor or host is a detail of the connection.
//! Adapters exist per wire protocol, and vendors are presets of a protocol (`settings`).
//! Secrets are references scoped by `secrets`; responses show them as `{ref, set}`.

mod azure;
pub mod secrets;
mod settings;

use kernel::{ApiError, Code};
use serde_json::{Value, json};
pub use settings::{Auth, AuthKind, Preset, Protocol, Settings, supports};

use crate::{
    config::{ModelConfig, ProviderKind},
    model::{OpenAiWire, Wire},
};

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::validation(msg)
}

/// A stored connection row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Row {
    pub id: String,
    pub display_name: String,
    pub protocol: Protocol,
    pub preset: Option<Preset>,
    pub base_url: Option<String>,
    pub region: Option<String>,
    pub api_version: Option<String>,
    pub auth: sqlx::types::Json<Auth>,
    pub allow_private_network: bool,
    pub enabled: bool,
}

pub const COLUMNS: &str =
    "id, display_name, protocol, preset, base_url, region, api_version, auth, allow_private_network, enabled";

impl Row {
    pub fn settings(&self) -> Settings {
        Settings {
            protocol: self.protocol,
            preset: self.preset,
            base_url: self.base_url.clone(),
            region: self.region.clone(),
            api_version: self.api_version.clone(),
            auth: self.auth.0.clone(),
            allow_private_network: self.allow_private_network,
        }
    }

    /// The operator view: the secret appears only as `{ref, set}`, where `set` means it
    /// resolves under the connection scope (`secrets`).
    pub async fn redacted(&self, secrets_dir: &std::path::Path) -> Value {
        let a = &self.auth.0;
        let secret = match &a.secret {
            Some(s) => {
                let set = secrets::resolve(s, secrets_dir).await.is_ok();
                Some(json!({ "ref": String::from(s.clone()), "set": set }))
            }
            None => None,
        };
        json!({
            "id": self.id,
            "display_name": self.display_name,
            "protocol": self.protocol,
            "preset": self.preset,
            "base_url": self.base_url,
            "region": self.region,
            "api_version": self.api_version,
            "auth": { "kind": a.kind, "header": a.header, "secret": secret },
            "allow_private_network": self.allow_private_network,
            "enabled": self.enabled,
        })
    }
}

pub async fn load(conn: &mut sqlx::PgConnection, id: &str) -> Result<Option<Row>, sqlx::Error> {
    let sql = format!("SELECT {COLUMNS} FROM connections WHERE id = $1");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await
}

/// Check a model resource's connection when a revision is saved: it exists, serves every
/// capability the resource declares, and the resource is priced unless the connection is
/// exempt. The row is read `FOR SHARE`, so a connection edit (which holds `FOR UPDATE`) waits
/// for this transaction, and this one waits for it: neither can unprice the other.
pub async fn check_resource(
    conn: &mut sqlx::PgConnection,
    model: &ModelConfig,
    capabilities: &[String],
) -> Result<(), ApiError> {
    let Some(id) = &model.connection else {
        return Ok(());
    };
    let sql = format!("SELECT {COLUMNS} FROM connections WHERE id = $1 FOR SHARE");
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| bad(format!("connection {id:?} does not exist")))?;
    for cap in capabilities {
        if !supports(row.preset, cap) {
            return Err(bad(format!("connection {id:?} does not support {cap}")));
        }
    }
    if !pricing_exempt(&row.settings()) && model.pricing.is_none() {
        return Err(bad(PRICING_RULE));
    }
    Ok(())
}

/// Only an unauthenticated connection to a private network (a local Ollama, say) may serve
/// unpriced models. A credential or a public address means the provider can charge.
pub fn pricing_exempt(s: &Settings) -> bool {
    s.allow_private_network && s.auth.kind == AuthKind::None
}

const PRICING_RULE: &str =
    "a model resource needs pricing unless its connection allows private networks and sends no credential";

/// Refuse when a model resource's current revision uses connection `id` without pricing:
/// called before an edit ends the connection's pricing exemption.
pub async fn check_priced_users(conn: &mut sqlx::PgConnection, id: &str) -> Result<(), ApiError> {
    let unpriced: Option<String> = sqlx::query_scalar(
        "SELECT r.id FROM resources r
           JOIN resource_revisions v ON v.resource_id = r.id AND v.revision = r.current_revision
          WHERE r.kind = 'model' AND v.config->>'connection' = $1
            AND jsonb_typeof(v.config->'pricing') IS DISTINCT FROM 'object'
          ORDER BY r.id LIMIT 1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    match unpriced {
        Some(resource) => Err(bad(format!("{PRICING_RULE}; resource {resource:?} has none"))),
        None => Ok(()),
    }
}

/// Where a model resource's requests go, read at admission. A disabled connection refuses
/// new work with `unavailable` before anything is reserved. Endpoints are checked against the
/// egress policy again here, so a row written past the API cannot point a client anywhere.
pub async fn resolve(conn: &mut sqlx::PgConnection, model: &ModelConfig) -> Result<Wire, ApiError> {
    let Some(id) = &model.connection else {
        return match model.provider {
            Some(ProviderKind::Bedrock) => Ok(Wire::Bedrock {
                region: model.region.clone().unwrap_or_default(),
            }),
            Some(ProviderKind::HttpFixture) => {
                let endpoint = model.endpoint.clone().unwrap_or_default();
                egress_ok(&endpoint, true)?;
                Ok(Wire::Fixture { endpoint })
            }
            None => Err(ApiError::internal("model resource has no provider")),
        };
    };
    let row = load(conn, id)
        .await?
        .ok_or_else(|| ApiError::internal("model resource names a missing connection"))?;
    if !row.enabled {
        return Err(ApiError::new(Code::Unavailable));
    }
    if row.protocol == Protocol::OpenaiCompatible {
        egress_ok(row.base_url.as_deref().unwrap_or(""), row.allow_private_network)?;
    }
    Ok(wire(&row))
}

/// A stored endpoint that fails the egress policy is `unavailable`; the URL is never logged.
fn egress_ok(url: &str, allow_private: bool) -> Result<(), ApiError> {
    crate::egress::check_url(url, allow_private)
        .map(|_| ())
        .map_err(|e| {
            tracing::error!(cause = e.0, "stored model endpoint fails the egress policy");
            ApiError::new(Code::Unavailable)
        })
}

fn wire(row: &Row) -> Wire {
    let base_url = row.base_url.clone().unwrap_or_default();
    match row.protocol {
        Protocol::Bedrock => Wire::Bedrock {
            region: row.region.clone().unwrap_or_default(),
        },
        Protocol::OpenaiCompatible => Wire::OpenAi(OpenAiWire {
            base_url,
            auth: row.auth.0.clone(),
            api_version: row.api_version.clone(),
            sends_dimensions: settings::sends_dimensions(row.preset),
            max_completion_tokens: settings::completion_tokens(row.preset),
            allow_private_network: row.allow_private_network,
        }),
    }
}
