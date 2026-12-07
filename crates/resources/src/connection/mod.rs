//! Connections: the protocol, endpoint, region and credential reference a model resource uses.
//! Resources are grouped by capability; the vendor or host is a detail of the connection.
//! Adapters exist per wire protocol, and vendors are presets of a protocol (`settings`).
//! Secrets are references scoped by `secrets`; responses show them as `{ref, set}`.

mod azure;
pub(crate) mod probe;
pub mod secrets;
mod settings;

use kernel::{ApiError, Code};
use serde_json::{Value, json};
pub use settings::{Auth, AuthKind, Preset, Protocol, Settings, structured_output, supports};

use crate::{
    capabilities::Shape,
    config::{ModelConfig, ProviderKind, is_region},
    egress,
    model::{HttpWire, OpenAiWire, Wire},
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

/// Check that a saved model revision's connection exists and serves every declared capability.
/// Inline Bedrock and non-exempt connections require base pricing above zero and a positive
/// cache-write rate when set. The row is read `FOR SHARE`, so a connection edit (which holds
/// `FOR UPDATE`) waits for this transaction, and this one waits for it.
pub async fn check_resource(
    conn: &mut sqlx::PgConnection,
    model: &ModelConfig,
    capabilities: &[String],
) -> Result<(), ApiError> {
    let priced = model.priced();
    let zero_cache_write = model
        .pricing
        .is_some_and(|pricing| pricing.cache_write_micros_per_mtok == Some(0));
    let Some(id) = &model.connection else {
        if model.provider == Some(ProviderKind::Bedrock) {
            if !priced {
                return Err(bad(BEDROCK_PRICING));
            }
            if zero_cache_write {
                return Err(bad(CACHE_WRITE_PRICING));
            }
        }
        return Ok(());
    };
    let sql = format!("SELECT {COLUMNS} FROM connections WHERE id = $1 FOR SHARE");
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| bad(format!("connection {id:?} does not exist")))?;
    for cap in capabilities {
        if !supports(row.protocol, row.preset, cap) {
            return Err(bad(format!("connection {id:?} does not support {cap}")));
        }
    }
    crate::capabilities::check_flags(model, Shape::of(model, Some(&row))).map_err(bad)?;
    if (!priced || zero_cache_write) && !pricing_exempt(&row.settings()).await {
        if !priced {
            return Err(bad(PRICING_RULE));
        }
        return Err(bad(CACHE_WRITE_PRICING));
    }
    Ok(())
}

/// Only an unauthenticated connection that actually reaches a private network (a local
/// Ollama, say) may serve unpriced models: `allow_private_network`, auth `none`, and a base URL
/// whose host is a private IP literal or resolves, now, only to private addresses. A
/// credential or a public address means the provider can charge. Resolution is bounded and
/// fails closed (`egress::private_only`); it is checked on save, on connection edits and at
/// admission, so a name that starts resolving to a public address stops unpriced calls.
pub async fn pricing_exempt(s: &Settings) -> bool {
    s.protocol == Protocol::OpenaiCompatible
        && s.allow_private_network
        && s.auth.kind == AuthKind::None
        && egress::private_only(s.base_url.as_deref().unwrap_or("")).await
}

const PRICING_RULE: &str = "a model resource needs pricing above zero unless its connection allows private networks, \
     sends no credential and reaches only private addresses";
const BEDROCK_PRICING: &str = "a bedrock model resource needs pricing above zero";
const CACHE_WRITE_PRICING: &str =
    "cache_write_micros_per_mtok must be above zero when set; omit it to bill cache writes at the input rate";
/// Shown to the caller when admission refuses an unpriced paid call. Fixed text.
const UNPRICED_CALL: &str = "This model resource has no pricing and its connection is not a private, keyless one. An operator must set pricing.";

/// Refuse when a model resource's current revision uses connection `id` without pricing above
/// zero (`ModelConfig::priced`) or sets a zero `cache_write_micros_per_mtok`: called before an
/// edit ends the connection's pricing exemption.
pub async fn check_priced_users(conn: &mut sqlx::PgConnection, id: &str) -> Result<(), ApiError> {
    let unpriced: Option<(String, bool)> = sqlx::query_as(
        "SELECT r.id,
                (jsonb_typeof(v.config->'pricing') IS DISTINCT FROM 'object'
                 OR COALESCE((v.config #>> '{pricing,input_micros_per_mtok}')::bigint, 0) <= 0
                 OR (COALESCE((v.config #>> '{pricing,output_micros_per_mtok}')::bigint, 0) <= 0
                     AND (jsonb_typeof(v.config->'generate') = 'object'
                          OR jsonb_typeof(v.config->'decide') = 'object'))) AS missing_base
           FROM resources r
           JOIN resource_revisions v ON v.resource_id = r.id AND v.revision = r.current_revision
          WHERE r.kind = 'model' AND v.config->>'connection' = $1
            AND (jsonb_typeof(v.config->'pricing') IS DISTINCT FROM 'object'
                 OR COALESCE((v.config #>> '{pricing,input_micros_per_mtok}')::bigint, 0) <= 0
                 OR (COALESCE((v.config #>> '{pricing,output_micros_per_mtok}')::bigint, 0) <= 0
                     AND (jsonb_typeof(v.config->'generate') = 'object'
                          OR jsonb_typeof(v.config->'decide') = 'object'))
                 OR (jsonb_typeof(v.config->'pricing'->'cache_write_micros_per_mtok') = 'number'
                     AND (v.config #>> '{pricing,cache_write_micros_per_mtok}')::bigint <= 0))
          ORDER BY missing_base DESC, r.id LIMIT 1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    match unpriced {
        Some((resource, true)) => Err(bad(format!("{PRICING_RULE}; resource {resource:?} has none"))),
        Some((resource, false)) => Err(bad(format!(
            "{CACHE_WRITE_PRICING}; resource {resource:?} sets it to zero"
        ))),
        None => Ok(()),
    }
}

/// Where a model resource's requests go, read at admission. A disabled connection refuses
/// new work with `unavailable` before anything is reserved. Endpoints (with the https rule for
/// credentials) and Bedrock regions are checked again here, so a row written past the API cannot
/// point a client anywhere. An unpriced resource is refused unless its connection is
/// pricing-exempt now (an inline Bedrock one never is), so a stored revision from before the
/// rule loads but cannot spend. A call admitted under the exemption gets a private-only client
/// ([`egress::Reach`]), so the address check holds at connect as well as here. Also returns the
/// connection's settings the wire was built from (none for an inline provider), which the
/// admission transaction checks again.
pub async fn resolve(
    db: &sqlx::PgPool,
    model: &ModelConfig,
    fixtures: bool,
) -> Result<(Wire, Shape, Option<Settings>), ApiError> {
    fixture_allowed(model, fixtures)?;
    let Some(id) = &model.connection else {
        return match model.provider {
            Some(ProviderKind::Bedrock) => {
                if !model.priced() {
                    return Err(unpriced());
                }
                let wire = Wire::Bedrock {
                    region: region_ok(model.region.as_deref())?,
                };
                Ok((wire, Shape::Bedrock, None))
            }
            Some(ProviderKind::HttpFixture) => {
                let endpoint = model.endpoint.clone().unwrap_or_default();
                egress_ok(&endpoint, true, false)?;
                Ok((Wire::Fixture { endpoint }, Shape::Fixture, None))
            }
            None => Err(ApiError::internal("model resource has no provider")),
        };
    };
    // The pooled connection goes back before the exemption's DNS lookup below.
    let row = load(&mut *db.acquire().await?, id)
        .await?
        .ok_or_else(|| ApiError::internal("model resource names a missing connection"))?;
    if !row.enabled {
        return Err(ApiError::new(Code::Unavailable));
    }
    match row.protocol {
        Protocol::OpenaiCompatible | Protocol::Anthropic | Protocol::Gemini | Protocol::Cohere => {
            egress_ok(
                row.base_url.as_deref().unwrap_or(""),
                row.allow_private_network,
                row.auth.0.kind != AuthKind::None,
            )?;
        }
        Protocol::Bedrock => {
            region_ok(row.region.as_deref())?;
        }
        // Saving refuses a model resource on a store connection (`supports`); a row written
        // past the API is refused here.
        p if p.is_store() => return Err(ApiError::new(Code::Unavailable)),
        _ => {}
    }
    let exempt = !model.priced();
    if exempt && !pricing_exempt(&row.settings()).await {
        return Err(unpriced());
    }
    Ok((
        wire(&row, exempt)?,
        Shape::of(model, Some(&row)),
        Some(row.settings()),
    ))
}

/// Why an inline fixture resource is refused when `dev_fixture_providers` is off.
pub const FIXTURE_RULE: &str =
    "the http_fixture provider is a test fixture; it needs dev_fixture_providers in the server config";

/// The inline `http_fixture` provider only runs where the deployment config allows it (local
/// development and tests). Checked on save and at every admission, so a stored revision or a
/// row written past the API cannot run it on a server without the flag.
pub fn fixture_allowed(model: &ModelConfig, allowed: bool) -> Result<(), ApiError> {
    if model.provider == Some(ProviderKind::HttpFixture) && !allowed {
        tracing::warn!("inline fixture provider refused: dev_fixture_providers is off");
        return Err(ApiError::with_message(Code::Unavailable, FIXTURE_RULE));
    }
    Ok(())
}

fn unpriced() -> ApiError {
    tracing::error!("unpriced model call refused: the connection is not pricing-exempt");
    ApiError::with_message(Code::Unavailable, UNPRICED_CALL)
        .fix("Ask an operator to set pricing on this model resource.")
}

/// A stored Bedrock region that fails validation is `unavailable`; the value is never logged.
fn region_ok(region: Option<&str>) -> Result<String, ApiError> {
    match region {
        Some(r) if is_region(r) => Ok(r.to_owned()),
        _ => {
            tracing::error!("stored bedrock region fails validation");
            Err(ApiError::new(Code::Unavailable))
        }
    }
}

/// A stored endpoint that fails the egress policy is `unavailable`; the URL is never logged.
pub(crate) fn egress_ok(url: &str, allow_private: bool, credential: bool) -> Result<(), ApiError> {
    egress::check_url(url, allow_private, credential)
        .map(|_| ())
        .map_err(|e| {
            tracing::error!(cause = e.0, "stored model endpoint fails the egress policy");
            ApiError::new(Code::Unavailable)
                .fix("The model connection's endpoint fails the egress policy; ask an operator to fix the connection.")
        })
}

/// `exempt`: the call was admitted under the pricing exemption, so its client reaches private
/// addresses only. The bit is part of the wire, so exempt and priced clients are never shared.
fn wire(row: &Row, exempt: bool) -> Result<Wire, ApiError> {
    let base_url = row.base_url.clone().unwrap_or_default();
    let reach = egress::Reach {
        allow_private: row.allow_private_network,
        private_only: exempt,
    };
    Ok(match row.protocol {
        Protocol::Bedrock => Wire::Bedrock {
            region: row.region.clone().unwrap_or_default(),
        },
        Protocol::OpenaiCompatible => Wire::OpenAi(OpenAiWire {
            base_url,
            auth: row.auth.0.clone(),
            api_version: row.api_version.clone(),
            sends_dimensions: settings::sends_dimensions(row.preset),
            max_completion_tokens: settings::completion_tokens(row.preset),
            structured_output: settings::structured_output(row.preset),
            reach,
        }),
        Protocol::Anthropic => Wire::Anthropic(http_wire(row, base_url, reach)),
        Protocol::Gemini => Wire::Gemini {
            http: http_wire(row, base_url, reach),
            vertex: row.preset == Some(Preset::VertexAi),
        },
        Protocol::Cohere => Wire::Cohere(http_wire(row, base_url, reach)),
        // Vector stores serve no model capability.
        _ => return Err(ApiError::new(Code::Unavailable)),
    })
}

fn http_wire(row: &Row, base_url: String, reach: egress::Reach) -> HttpWire {
    HttpWire {
        base_url,
        auth: row.auth.0.clone(),
        api_version: row.api_version.clone(),
        reach,
    }
}
