//! Versioned resource configuration, validated per kind when an operator saves a revision.
//! Credentials are `SecretRef` strings; responses show them only as `{ref, set}`.

use kernel::{ApiError, Kernel, secret::SecretRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlConfig {
    /// Least-privilege read-only role that can read only the approved views.
    pub database_url: SecretRef,
    /// The only schema on the statement's search path.
    pub schema: String,
    pub max_rows: Option<u32>,
    pub max_bytes: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub operations: Vec<SqlOperation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlOperation {
    pub name: String,
    /// Shown to app users next to the operation; never the statement itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub sql: String,
    #[serde(default)]
    pub params: Vec<SqlParam>,
    pub max_rows: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlParam {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: ParamType,
    #[serde(default)]
    pub required: bool,
    pub max_len: Option<usize>,
    pub min: Option<i64>,
    pub max: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    Text,
    Int,
    Bool,
    Date,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorConfig {
    pub database_url: SecretRef,
    /// Schema holding `corpora`, `documents` and `chunks` (see deploy/local/seed).
    pub schema: String,
    pub max_matches: Option<u32>,
}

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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbedModel {
    pub model: String,
    pub version: String,
    pub dimensions: u32,
}

/// Micro-dollars per million tokens.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub input_micros_per_mtok: i64,
    pub output_micros_per_mtok: i64,
}

#[derive(Debug, Clone)]
pub enum ResourceConfig {
    Sql(SqlConfig),
    Vector(VectorConfig),
    Model(ModelConfig),
}

pub fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some('a'..='z' | '_'))
        && s.len() <= 63
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::validation(msg)
}

impl ResourceConfig {
    pub fn parse(kind: &str, value: Value) -> Result<Self, ApiError> {
        let cfg = match kind {
            "sql" => Self::Sql(serde_json::from_value(value).map_err(|e| bad(e.to_string()))?),
            "vector" => Self::Vector(serde_json::from_value(value).map_err(|e| bad(e.to_string()))?),
            "model" => Self::Model(serde_json::from_value(value).map_err(|e| bad(e.to_string()))?),
            _ => return Err(bad("kind must be sql, vector or model")),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<(), ApiError> {
        match self {
            Self::Sql(c) => validate_sql(c),
            Self::Vector(c) if !is_ident(&c.schema) => Err(bad("schema must be a lowercase identifier")),
            Self::Vector(_) => Ok(()),
            Self::Model(c) => validate_model(c),
        }
    }

    pub fn capabilities(&self) -> Vec<String> {
        let caps: Vec<&str> = match self {
            Self::Sql(_) => vec!["sql.query"],
            Self::Vector(_) => vec!["vector.search"],
            Self::Model(m) => [
                m.generate.as_ref().map(|_| "model.generate"),
                m.embed.as_ref().map(|_| "model.embed"),
                m.decide.as_ref().map(|_| "model.decide"),
            ]
            .into_iter()
            .flatten()
            .collect(),
        };
        caps.into_iter().map(String::from).collect()
    }

    pub fn to_value(&self) -> Value {
        let v = match self {
            Self::Sql(c) => serde_json::to_value(c),
            Self::Vector(c) => serde_json::to_value(c),
            Self::Model(c) => serde_json::to_value(c),
        };
        v.unwrap_or(Value::Null)
    }
}

/// Replace every top-level `database_url` with `{ref, set}`; resolved values never leave.
pub fn redact(config: &Value) -> Value {
    let mut out = config.clone();
    if let Some(obj) = out.as_object_mut()
        && let Some(Value::String(r)) = obj.get("database_url").cloned()
    {
        let set = SecretRef::try_from(r.clone())
            .ok()
            .is_some_and(|s| s.resolve().is_ok());
        obj.insert("database_url".into(), json!({ "ref": r, "set": set }));
    }
    out
}

fn validate_sql(c: &SqlConfig) -> Result<(), ApiError> {
    if !is_ident(&c.schema) {
        return Err(bad("schema must be a lowercase identifier"));
    }
    if c.operations.is_empty() {
        return Err(bad("at least one operation is required"));
    }
    let mut names = std::collections::HashSet::new();
    for op in &c.operations {
        if !is_ident(&op.name) || !names.insert(op.name.as_str()) {
            return Err(bad(format!(
                "operation name {:?} is invalid or repeated",
                op.name
            )));
        }
        if op.sql.trim().is_empty() || op.sql.len() > 10_000 || op.sql.contains(';') {
            return Err(bad(format!(
                "operation {} must be one statement without ';'",
                op.name
            )));
        }
        let max_placeholder = placeholders(&op.sql).into_iter().max().unwrap_or(0);
        if max_placeholder != op.params.len() {
            return Err(bad(format!(
                "operation {} uses ${max_placeholder} but declares {} params",
                op.name,
                op.params.len()
            )));
        }
        let mut pnames = std::collections::HashSet::new();
        for p in &op.params {
            if !is_ident(&p.name) || !pnames.insert(p.name.as_str()) {
                return Err(bad(format!("param name {:?} is invalid or repeated", p.name)));
            }
            if p.ty == ParamType::Text && !p.max_len.is_some_and(|n| (1..=10_000).contains(&n)) {
                return Err(bad(format!("text param {} needs max_len 1..10000", p.name)));
            }
        }
    }
    Ok(())
}

/// `$n` placeholder numbers used in a statement.
fn placeholders(sql: &str) -> Vec<usize> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if let Ok(n) = sql[start..end].parse() {
                out.push(n);
            }
            i = end.max(start);
        } else {
            i += 1;
        }
    }
    out
}

/// An AWS region name as stored: 1-32 lowercase letters, digits or '-'. Checked on save and
/// again at admission (`connection::resolve`).
pub fn is_region(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Connection and resource ids share one form: `^[a-z][a-z0-9-]{1,39}$`.
pub fn is_connection_id(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some('a'..='z'))
        && (2..=40).contains(&s.len())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn validate_model(c: &ModelConfig) -> Result<(), ApiError> {
    if c.generate.is_none() && c.embed.is_none() && c.decide.is_none() {
        return Err(bad("a model resource needs generate, embed or decide"));
    }
    match (c.provider, &c.connection) {
        (None, Some(id)) => {
            // The connection's existence and capabilities are checked against the database
            // when the revision is saved (`connection::check_resource`).
            if !is_connection_id(id) {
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
    if c.pricing
        .is_some_and(|p| p.input_micros_per_mtok < 0 || p.output_micros_per_mtok < 0)
    {
        return Err(bad("pricing must not be negative"));
    }
    if c.timeout_secs == Some(0) {
        return Err(bad("timeout_secs must be positive"));
    }
    Ok(())
}

/// Load the configuration for a recorded revision.
pub async fn load_revision(
    conn: &mut sqlx::PgConnection,
    resource_id: &str,
    revision: i32,
) -> Result<(String, ResourceConfig, Vec<String>), ApiError> {
    let (kind, config, caps): (String, Value, Vec<String>) = sqlx::query_as(
        "SELECT r.kind, v.config, v.capabilities FROM resources r
           JOIN resource_revisions v ON v.resource_id = r.id AND v.revision = $2
          WHERE r.id = $1",
    )
    .bind(resource_id)
    .bind(revision)
    .fetch_one(&mut *conn)
    .await?;
    let parsed =
        ResourceConfig::parse(&kind, config).map_err(|_| ApiError::internal("stored config invalid"))?;
    Ok((kind, parsed, caps))
}

/// Effective model timeout: the revision's value capped by the deployment limit.
pub fn model_timeout(kernel: &Kernel, m: &ModelConfig) -> std::time::Duration {
    let cap = kernel.config.limits.model_timeout_secs;
    std::time::Duration::from_secs(m.timeout_secs.unwrap_or(cap).min(cap))
}
