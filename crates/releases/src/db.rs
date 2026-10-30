//! Release rows, the per-request app lookup and an in-memory cache of validated manifests
//! (immutable once validated, so caching by `(app, release)` is safe).

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, RwLock},
};

use kernel::{ApiError, Kernel};
use serde_json::Value;

use crate::manifest::Manifest;

const MANIFEST_CACHE_ENTRIES: usize = 64;

#[derive(Default)]
pub struct ManifestCache {
    inner: RwLock<HashMap<(String, String), Arc<Manifest>>>,
}

impl ManifestCache {
    /// A validated or retired release's manifest. Callers decide whether the state may serve.
    pub async fn get(
        &self,
        kernel: &Kernel,
        app: &str,
        release: &str,
    ) -> Result<Option<Arc<Manifest>>, ApiError> {
        let key = (app.to_owned(), release.to_owned());
        if let Some(m) = self.inner.read().ok().and_then(|c| c.get(&key).cloned()) {
            return Ok(Some(m));
        }
        let row: Option<Value> = sqlx::query_scalar(
            "SELECT manifest FROM releases WHERE app_id = $1 AND release_id = $2 AND state IN ('validated', 'retired')",
        )
        .bind(app)
        .bind(release)
        .fetch_optional(&kernel.db)
        .await?;
        let Some(value) = row else { return Ok(None) };
        let manifest: Manifest = serde_json::from_value(value).map_err(ApiError::internal)?;
        let manifest = Arc::new(manifest);
        if let Ok(mut c) = self.inner.write() {
            if c.len() >= MANIFEST_CACHE_ENTRIES {
                c.clear();
            }
            c.insert(key, manifest.clone());
        }
        Ok(Some(manifest))
    }
}

/// What an app-origin request needs from the control database, in one read.
pub struct AppRow {
    pub enabled: bool,
    pub protected: bool,
    pub header_policy: Value,
    pub active_release: Option<String>,
    /// The release named by a `/_r/<release>/` path was activated at least once and is not
    /// retired. Never-activated releases are reachable only through preview.
    pub pinned_servable: bool,
}

type AppTuple = (bool, String, Value, Option<String>, bool);

pub async fn app_row(kernel: &Kernel, app: &str, pinned: Option<&str>) -> Result<Option<AppRow>, ApiError> {
    let row: Option<AppTuple> = sqlx::query_as(
        "SELECT a.enabled, a.asset_visibility, a.header_policy, a.active_release,
                EXISTS (SELECT 1 FROM releases r
                  WHERE r.app_id = a.id AND r.release_id = $2 AND r.state = 'validated'
                    AND r.activated_at IS NOT NULL)
           FROM apps a WHERE a.id = $1",
    )
    .bind(app)
    .bind(pinned)
    .fetch_optional(&kernel.db)
    .await?;
    Ok(row.map(
        |(enabled, visibility, header_policy, active_release, pinned_servable)| AppRow {
            enabled,
            protected: visibility != "public",
            header_policy,
            active_release,
            pinned_servable,
        },
    ))
}

pub fn release_dir(kernel: &Kernel, app: &str, release: &str) -> PathBuf {
    kernel.config.artifacts_dir.join(app).join(release)
}

/// Free bytes available to the service user on the filesystem holding `path`.
pub fn free_disk_bytes(path: &std::path::Path) -> std::io::Result<u64> {
    let s = rustix::fs::statvfs(path).map_err(std::io::Error::from)?;
    Ok(s.f_bavail.saturating_mul(s.f_frsize))
}

/// Operator, or publisher of `app`, read from the database (never from the session snapshot
/// alone, so a revoked publisher loses access at once).
pub async fn can_publish(kernel: &Kernel, principal: uuid::Uuid, app: &str) -> Result<bool, ApiError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM principals WHERE id = $1 AND is_operator)
             OR EXISTS (SELECT 1 FROM app_publishers WHERE principal_id = $1 AND app_id = $2)",
    )
    .bind(principal)
    .bind(app)
    .fetch_one(&kernel.db)
    .await?)
}
