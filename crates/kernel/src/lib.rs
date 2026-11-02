//! Shared foundation for every middleware crate: configuration, errors, request context,
//! authorization and audit. Kept small; behavior lives in the owning crates.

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

use sqlx::{PgPool, postgres::PgPoolOptions};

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

impl Kernel {
    /// Startup errors are plain strings: printed once, then the process exits.
    pub async fn connect(config: Config) -> Result<Self, String> {
        let url = config
            .database_url
            .resolve_blocking_pool()
            .await
            .map_err(|e| e.to_string())?;
        let db = PgPoolOptions::new()
            .max_connections(16)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect(url.expose())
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
