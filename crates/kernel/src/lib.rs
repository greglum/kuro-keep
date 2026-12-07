//! Shared foundation for every middleware crate: configuration, errors, request context,
//! authorization and audit. Kept small; behavior lives in the owning crates.

pub mod api_key;
pub mod audit;
pub mod authz;
pub mod config;
pub mod context;
pub mod csv;
pub mod env;
pub mod error;
pub mod extract;
pub mod id;
pub mod openapi;
pub mod operator_token;
pub mod ratelimit;
pub mod secret;
pub mod telemetry_config;
#[cfg(feature = "test-support")]
pub mod test_db;
pub mod trace_context;

use std::sync::Arc;

use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

pub use config::Config;
pub use error::{ApiError, ApiResult, Code};
pub use extract::{Body, Params, PathArgs, page_limit};

/// State shared by every handler. Crate-specific state lives in the owning crate's own type.
#[derive(Clone)]
pub struct Kernel {
    pub config: Arc<Config>,
    pub db: PgPool,
}

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Legacy and current SHA-384 checksums of `migrations/2014_guardrails.sql` across its
/// comment-only update. Both ends of the transition are pinned so any future edit to 2014 is never
/// silently accepted.
const LEGACY_2014_CHECKSUM_HEX: &str =
    "6e6849a57b0e6445225082824b6afc71fa4b53bba9a2717870e8d98da24367c205e319e5397fc648690bb7183656b48e";
const CURRENT_2014_CHECKSUM_HEX: &str =
    "19cabc969aa5cd57fe5b0e756a86db0a62710cac87aff3987cf3fda80e6d0664f7eb63718c7d586bd45a6e1e12fe5d16";

/// Reconcile the exact pinned comment-only migration 2014 checksum transition before `migrator`.
pub async fn reconcile_legacy_checksums(
    conn: &mut sqlx::PgConnection,
    migrator: &sqlx::migrate::Migrator,
) -> Result<(), sqlx::Error> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(());
    }
    let Some(current) = migrator.iter().find(|m| m.version == 2014) else {
        return Ok(());
    };
    let (Ok(old_bytes), Ok(expected_new_bytes)) = (
        hex::decode(LEGACY_2014_CHECKSUM_HEX),
        hex::decode(CURRENT_2014_CHECKSUM_HEX),
    ) else {
        return Ok(());
    };
    if current.checksum.as_ref() != expected_new_bytes.as_slice() {
        return Ok(());
    }
    sqlx::query("UPDATE _sqlx_migrations SET checksum = $1 WHERE version = 2014 AND checksum = $2")
        .bind(expected_new_bytes.as_slice())
        .bind(old_bytes.as_slice())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The session `statement_timeout` for every control-database connection, so a stuck statement
/// cannot hold a pool connection or its locks forever. Request-path queries must finish inside
/// the 30-second default request timeout and retention prunes in small batches. Migrations set
/// their own limits on the connection they run on (`migrate` in the server binary). A
/// `SET LOCAL statement_timeout` (vector search) still overrides it per transaction.
/// The backup's snapshot transaction is idle, not one long statement, and the host's `pg_dump`
/// uses its own connection, so neither is bounded by this.
const CONTROL_STATEMENT_TIMEOUT: &str = "120s";

impl Kernel {
    /// Startup errors are plain strings: printed once, then the process exits.
    pub async fn connect(config: Config) -> Result<Self, String> {
        let url = config
            .database_url
            .resolve_blocking_pool()
            .await
            .map_err(|e| e.to_string())?;
        let options = url
            .expose()
            .parse::<PgConnectOptions>()
            .map_err(|e| format!("invalid control database URL: {e}"))?
            .options([("statement_timeout", CONTROL_STATEMENT_TIMEOUT)]);
        let db = PgPoolOptions::new()
            .max_connections(16)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_with(options)
            .await
            .map_err(|e| format!("cannot connect to the control database: {e}"))?;
        Ok(Self {
            config: Arc::new(config),
            db,
        })
    }
}

/// SHA-256 hex digest helper used for tokens and keys.
pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(data.as_ref()))
}

/// Choose between a live SQL filter clause and a typed no-op placeholder so PostgreSQL plans
/// indexed predicates instead of scanning a shared `$n IS NULL OR ...` branch.
pub fn optional_sql(sent: bool, present: &'static str, absent: &'static str) -> &'static str {
    if sent { present } else { absent }
}

/// Deserialize an optional nullable JSON field, distinguishing an omitted field (`None`),
/// an explicit `null` (`Some(None)`), and a value (`Some(Some(v))`).
pub fn nullable<'de, T, D>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(d).map(Some)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    #[derive(Deserialize, PartialEq, Debug)]
    struct PatchSample {
        #[serde(default, deserialize_with = "super::nullable")]
        value: Option<Option<String>>,
    }

    #[test]
    fn nullable_distinguishes_omitted_null_and_present() {
        assert_eq!(
            serde_json::from_str::<PatchSample>("{}")
                .expect("omitted field")
                .value,
            None
        );
        assert_eq!(
            serde_json::from_str::<PatchSample>(r#"{"value":null}"#)
                .expect("explicit null")
                .value,
            Some(None)
        );
        assert_eq!(
            serde_json::from_str::<PatchSample>(r#"{"value":"m1"}"#)
                .expect("string value")
                .value,
            Some(Some("m1".into()))
        );
    }
}
