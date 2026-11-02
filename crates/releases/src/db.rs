//! Release rows, the per-request app lookup and an in-memory cache of validated manifests
//! (immutable once validated, so caching by `(app, release)` is safe).

use std::{
    collections::{BTreeMap, HashMap},
    hash::Hash,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use kernel::{ApiError, Kernel};
use serde_json::Value;

use crate::manifest::Manifest;

/// Estimated bytes of parsed manifests the cache keeps. A manifest near the upload limits
/// (25,000 files in 8 MiB of JSON) parses to about 10 MiB, so this holds three of those or a
/// few hundred ordinary ones, well inside the container's memory limit.
const MANIFEST_CACHE_BYTES: usize = 32 << 20;

/// Parsed manifests, least recently used evicted first once their estimated size passes the
/// budget. Anonymous visitors choose which activated release loads through `/_r/<release>/`, so
/// the bound is on bytes, not entries.
pub struct ManifestCache {
    inner: Mutex<ByteLru<(String, String), Arc<Manifest>>>,
}

impl Default for ManifestCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(ByteLru::new(MANIFEST_CACHE_BYTES)),
        }
    }
}

impl ManifestCache {
    /// A validated or retired release's manifest. Callers decide whether the state may serve.
    /// A retired release whose files retention removed has no manifest left, so it reads as
    /// absent.
    pub async fn get(
        &self,
        kernel: &Kernel,
        app: &str,
        release: &str,
    ) -> Result<Option<Arc<Manifest>>, ApiError> {
        let key = (app.to_owned(), release.to_owned());
        if let Some(m) = self.inner.lock().ok().and_then(|mut c| c.get(&key)) {
            return Ok(Some(m));
        }
        let row: Option<Value> = sqlx::query_scalar(
            "SELECT manifest FROM releases WHERE app_id = $1 AND release_id = $2
                AND state IN ('validated', 'retired') AND manifest IS NOT NULL",
        )
        .bind(app)
        .bind(release)
        .fetch_optional(&kernel.db)
        .await?;
        let Some(value) = row else { return Ok(None) };
        let manifest: Manifest = serde_json::from_value(value).map_err(ApiError::internal)?;
        let bytes = estimated_bytes(&manifest);
        let manifest = Arc::new(manifest);
        if let Ok(mut c) = self.inner.lock() {
            c.insert(key, manifest.clone(), bytes);
        }
        Ok(Some(manifest))
    }
}

/// Heap bytes a parsed manifest holds, near enough to budget by: string lengths plus a fixed
/// cost per entry for `String` headers and map nodes. Within 6% of the allocated size when
/// measured for 344 to 25,000 files.
fn estimated_bytes(m: &Manifest) -> usize {
    const ENTRY: usize = 96;
    let pair = |a: &str, b: &str| a.len() + b.len() + ENTRY;
    let r = &m.routing;
    let files: usize = m.files.iter().map(|(k, f)| pair(k, &f.sha256)).sum();
    let redirects: usize = r.redirects.iter().map(|x| pair(&x.from, &x.to)).sum();
    let rewrites: usize = r.rewrites.iter().map(|x| pair(&x.from, &x.to)).sum();
    let cache: usize = m.cache.iter().map(|x| pair(&x.prefix, &x.cache_control)).sum();
    let lists: usize = m
        .stable_paths
        .iter()
        .chain(&m.cross_origin_resource)
        .map(|s| pair(s, ""))
        .sum();
    let fixed =
        pair(&m.app, &m.release) + pair(&m.base, &m.entry) + r.spa_fallback.as_ref().map_or(0, String::len);
    files + redirects + rewrites + cache + lists + fixed
}

/// A map bounded by the summed size its caller gives each value. Reads refresh recency; an
/// insert evicts least recently used entries until the total fits. A value larger than the
/// whole budget is not kept.
struct ByteLru<K, V> {
    budget: usize,
    total: usize,
    tick: u64,
    /// Value, its size and its last-use tick.
    entries: HashMap<K, (V, usize, u64)>,
    /// Last-use tick to key, oldest first.
    order: BTreeMap<u64, K>,
}

impl<K: Clone + Eq + Hash, V: Clone> ByteLru<K, V> {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            total: 0,
            tick: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        let (value, _, used) = self.entries.get_mut(key)?;
        self.tick += 1;
        self.order.remove(used);
        *used = self.tick;
        self.order.insert(self.tick, key.clone());
        Some(value.clone())
    }

    fn insert(&mut self, key: K, value: V, bytes: usize) {
        if let Some((_, old, used)) = self.entries.remove(&key) {
            self.total -= old;
            self.order.remove(&used);
        }
        if bytes > self.budget {
            return;
        }
        while self.total + bytes > self.budget {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, old, _)) = self.entries.remove(&oldest) {
                self.total -= old;
            }
        }
        self.tick += 1;
        self.total += bytes;
        self.order.insert(self.tick, key.clone());
        self.entries.insert(key, (value, bytes, self.tick));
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

#[cfg(test)]
mod tests {
    use super::ByteLru;

    #[test]
    fn evicts_least_recently_used_until_the_budget_fits() {
        let mut c = ByteLru::new(100);
        c.insert("a", 1, 40);
        c.insert("b", 2, 40);
        assert_eq!(c.get(&"a"), Some(1), "a is now the most recent");
        c.insert("c", 3, 40);
        assert_eq!(c.get(&"b"), None, "b was least recently used");
        assert_eq!((c.get(&"a"), c.get(&"c")), (Some(1), Some(3)));
        // One large entry pushes out as many as it needs.
        c.insert("d", 4, 90);
        assert_eq!((c.get(&"a"), c.get(&"c"), c.get(&"d")), (None, None, Some(4)));
        assert_eq!(c.total, 90);
        // Replacing a key frees its old size first; a value over the budget is not kept.
        c.insert("d", 5, 10);
        assert_eq!(c.total, 10);
        c.insert("e", 6, 101);
        assert_eq!((c.get(&"e"), c.get(&"d"), c.total), (None, Some(5), 10));
        assert_eq!(c.entries.len(), c.order.len());
    }
}
