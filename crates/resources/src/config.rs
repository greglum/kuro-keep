//! Versioned resource configuration, validated per kind when an operator saves a revision.
//! Credentials are `SecretRef` strings; responses show them only as `{ref, set}`.

use kernel::{ApiError, Kernel, secret::SecretRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The database a SQL resource reaches. Revisions saved before engines existed are PostgreSQL.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    #[default]
    Postgres,
    Sqlserver,
    Mysql,
}

impl Engine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Sqlserver => "sqlserver",
            Self::Mysql => "mysql",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlConfig {
    #[serde(default)]
    pub engine: Engine,
    /// Least-privilege read-only login that can read only the approved views: a URL for
    /// PostgreSQL and MySQL, an ADO.NET (or `jdbc:sqlserver://`) connection string for SQL Server.
    pub database_url: SecretRef,
    /// PostgreSQL: the only schema on the search path. MySQL: the default database. SQL Server:
    /// the schema browsed; statements name their objects with the schema.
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

/// A vector resource: a pgvector store (`database_url` and `schema`) or a vector store reached
/// through a search connection (`connection` and the operator's `corpora` mapping). Exactly one
/// form; checked on save (`search::config`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_url: Option<SecretRef>,
    /// Optional writer database URL reference for runtime document ingestion on pgvector resources.
    /// Read/search queries never use this reference; it is validated under the same secret scope
    /// and reserved-secret rules as `database_url` and redacted to `{ref, set}` in API views.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_database_url: Option<SecretRef>,
    /// Schema holding `corpora`, `documents` and `chunks` (see deploy/local/seed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// A search connection: a vector store or a managed retrieval service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// Managed retrieval: the price of one query in micro-dollars, reserved and settled against
    /// the app's allowance (0 for a service billed by capacity). Required on a managed
    /// connection, refused elsewhere (`search::config::check_for`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub micros_per_query: Option<i64>,
    /// How each corpus maps onto the store's collections or indexes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corpora: Vec<crate::search::config::StoreCorpus>,
    pub max_matches: Option<u32>,
}

impl VectorConfig {
    /// The pgvector store's read credential and schema, when this is the pgvector form.
    pub fn pgvector(&self) -> Option<(&SecretRef, &str)> {
        Some((self.database_url.as_ref()?, self.schema.as_deref()?))
    }

    /// The pgvector store's writer credential and schema, when runtime ingestion is configured.
    pub fn pgvector_writer(&self) -> Option<(&SecretRef, &str)> {
        Some((self.writer_database_url.as_ref()?, self.schema.as_deref()?))
    }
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

pub const RESERVED_SECRET: &str =
    "database_url may not be the control database URL or the OIDC client secret";

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::validation(msg)
}

impl ResourceConfig {
    pub fn parse(kind: &str, value: Value) -> Result<Self, ApiError> {
        let cfg = Self::decode(kind, value)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// The config's shape only; `parse` also applies the save rules. Serde error text can quote
    /// configuration values.
    fn decode(kind: &str, value: Value) -> Result<Self, ApiError> {
        match kind {
            "sql" => serde_json::from_value(value).map(Self::Sql),
            "vector" => serde_json::from_value(value).map(Self::Vector),
            "model" => serde_json::from_value(value).map(Self::Model),
            _ => return Err(bad("kind must be sql, vector or model")),
        }
        .map_err(|_| bad(format!("invalid {kind} config")))
    }

    fn validate(&self) -> Result<(), ApiError> {
        match self {
            Self::Sql(c) => crate::sql::statement::check(c).map_err(bad),
            Self::Vector(c) => crate::search::config::check(c).map_err(bad),
            Self::Model(c) => validate_model(c),
        }
    }

    pub fn capabilities(&self) -> Vec<String> {
        let caps: Vec<&str> = match self {
            Self::Sql(_) => vec!["sql.query"],
            // The original route stays on pgvector; every store serves the search contract.
            Self::Vector(c) if c.connection.is_some() => vec!["search.query"],
            Self::Vector(_) => vec!["vector.search", "search.query"],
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

    /// Every database URL secret reference configured on a SQL or pgvector resource
    /// (`database_url`, plus optional `writer_database_url` on pgvector), paired with whether
    /// it is a writer credential.
    pub fn database_refs(&self) -> Vec<&SecretRef> {
        match self {
            Self::Sql(c) => vec![&c.database_url],
            Self::Vector(c) => [c.database_url.as_ref(), c.writer_database_url.as_ref()]
                .into_iter()
                .flatten()
                .collect(),
            Self::Model(_) => Vec::new(),
        }
    }

    /// Refuse SQL/vector database refs matching the control DB URL or OIDC client secret.
    /// For `writer_database_url`, also refuse PostgreSQL URLs matching the control DB identity.
    pub async fn check_database_ref(&self, kernel: &Kernel) -> Result<(), ApiError> {
        let writer_ref = match self {
            Self::Vector(c) => c.writer_database_url.as_ref(),
            _ => None,
        };
        let refs = self.database_refs();
        if refs.is_empty() {
            return Ok(());
        }
        let c = &kernel.config;
        for r in refs {
            let is_writer = writer_ref.is_some_and(|w| std::ptr::eq(w, r));
            crate::sql::database_ref::check(r, kernel).await.map_err(bad)?;
            let value = crate::sql::database_ref::resolve(r, kernel).await.ok();
            let reserved = std::iter::once((&c.database_url, true))
                .chain(c.oidc.client_secret.as_ref().map(|s| (s, false)));
            for (s, is_control_db) in reserved {
                if s == r {
                    return Err(bad(RESERVED_SECRET));
                }
                let same_value = match &value {
                    Some(a) => s.resolve_blocking_pool().await.is_ok_and(|b| {
                        a.expose() == b.expose()
                            || (is_writer
                                && is_control_db
                                && crate::sql::database_ref::same_pg_identity(a.expose(), b.expose()))
                    }),
                    None => false,
                };
                if same_value {
                    return Err(bad(RESERVED_SECRET));
                }
            }
        }
        Ok(())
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

/// Replace every top-level `database_url` and `writer_database_url` with `{ref, set}`; resolved
/// values never leave. `set` reads the reference under its scope (`sql::database_ref`): one out
/// of scope (stored before that rule) answers `false` without reading the file or variable.
pub async fn redact(kernel: &Kernel, config: &Value) -> Value {
    let mut out = config.clone();
    if let Some(obj) = out.as_object_mut() {
        for field in ["database_url", "writer_database_url"] {
            if let Some(Value::String(r)) = obj.get(field).cloned() {
                let set = match SecretRef::try_from(r.clone()) {
                    Ok(s) => crate::sql::database_ref::resolve(&s, kernel).await.is_ok(),
                    Err(_) => false,
                };
                obj.insert(field.into(), json!({ "ref": r, "set": set }));
            }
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

fn validate_model(c: &ModelConfig) -> Result<(), ApiError> {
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

/// Load the configuration for a recorded revision. A stored revision that no longer parses or
/// passes a save rule is logged and answers `500`.
pub async fn load_revision(
    conn: &mut sqlx::PgConnection,
    resource_id: &str,
    revision: i32,
) -> Result<(String, ResourceConfig, Vec<String>), ApiError> {
    try_load_revision(conn, resource_id, revision)
        .await?
        .ok_or_else(|| ApiError::new(kernel::Code::Internal))
}

/// As `load_revision`, with a stored revision that fails to parse or fails a save rule as `None`
/// (logged), apart from database errors.
pub async fn try_load_revision(
    conn: &mut sqlx::PgConnection,
    resource_id: &str,
    revision: i32,
) -> Result<Option<(String, ResourceConfig, Vec<String>)>, ApiError> {
    let (kind, config, caps): (String, Value, Vec<String>) = sqlx::query_as(
        "SELECT r.kind, v.config, v.capabilities FROM resources r
           JOIN resource_revisions v ON v.resource_id = r.id AND v.revision = $2
          WHERE r.id = $1",
    )
    .bind(resource_id)
    .bind(revision)
    .fetch_one(&mut *conn)
    .await?;
    let Ok(parsed) = ResourceConfig::decode(&kind, config) else {
        tracing::error!(
            resource = resource_id,
            revision,
            rule = "shape",
            "stored revision does not parse"
        );
        return Ok(None);
    };
    if let Err(e) = parsed.validate() {
        // Rule messages name operations, parameters and keywords, never values or SQL.
        let rule = e.message.as_deref().unwrap_or("");
        tracing::error!(
            resource = resource_id,
            revision,
            rule,
            "stored revision fails a save rule"
        );
        return Ok(None);
    }
    Ok(Some((kind, parsed, caps)))
}

/// Effective model timeout: the revision's value capped by the deployment limit.
pub fn model_timeout(kernel: &Kernel, m: &ModelConfig) -> std::time::Duration {
    let cap = kernel.config.limits.model_timeout_secs;
    std::time::Duration::from_secs(m.timeout_secs.unwrap_or(cap).min(cap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_rejection_does_not_echo_the_invalid_value() {
        let config = json!({"engine": "private-config-value"});
        let error = ResourceConfig::parse("sql", config).expect_err("unknown engine");
        assert_eq!(error.message.as_deref(), Some("invalid sql config"));
    }
}
