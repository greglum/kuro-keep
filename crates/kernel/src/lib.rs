//! Shared foundation for every middleware crate: configuration, errors, request context,
//! authorization and audit. Kept small; behavior lives in the owning crates.

pub mod api_key;
pub mod audit;
pub mod authz;
pub mod config;
pub mod context;
pub mod error;
pub mod extract;
pub mod id;
pub mod openapi;
pub mod secret;
#[cfg(feature = "test-support")]
pub mod test_db;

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
