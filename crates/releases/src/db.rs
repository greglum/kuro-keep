//! Release rows, the per-request app lookup and an in-memory cache of validated manifests
//! (immutable once validated, so caching by `(app, release)` is safe).

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    hash::Hash,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
};

use kernel::{ApiError, Kernel};
use serde_json::Value;

use crate::manifest::Manifest;

/// Estimated bytes of parsed manifests the cache keeps. A manifest near the upload limits
/// (25,000 files in 8 MiB of JSON) parses to about 10 MiB, so this holds three of those or a
/// few hundred ordinary ones, well inside the container's memory limit.
const MANIFEST_CACHE_BYTES: usize = 32 << 20;

/// Manifest loads that may run at once, across all releases. Near the upload limits a load holds
/// the 8 MiB row text and about 10 MiB of parsed manifest, so loads in flight stay a small
/// multiple of that beside the cache's budget however many requests miss together. A pooled
/// connection keeps its largest receive buffer until it closes, so each load closes its
/// connection instead of returning it (`close_on_drop`); without that, 16 connections could each
/// keep 8 MiB.
const MANIFEST_LOADS: usize = 2;

type Key = (String, String);

/// Parsed manifests, least recently used evicted first once their estimated size passes the
/// budget. Anonymous visitors choose which activated release loads through `/_r/<release>/`, so
/// the bound is on bytes, not entries. Callers reach `get` only for a release that exists:
/// `/_r/` paths after `app_row`'s `pinned_servable` check, the active release, and a preview
/// grant's release.
pub struct ManifestCache {
    inner: Mutex<ByteLru<Key, Arc<Manifest>>>,
    /// One entry per release being loaded, removed when its load ends, so the map holds at most
    /// one entry per request in flight. Concurrent misses for one release wait on the first load
    /// and then read it from the cache (single flight); other releases do not wait on it.
    flights: Mutex<HashMap<Key, Arc<tokio::sync::Mutex<()>>>>,
    loads: tokio::sync::Semaphore,
}

impl Default for ManifestCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(ByteLru::new(MANIFEST_CACHE_BYTES)),
            flights: Mutex::default(),
            loads: tokio::sync::Semaphore::new(MANIFEST_LOADS),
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
        self.get_or_load((app.to_owned(), release.to_owned()), || async {
            // Read as text and parse once, straight into `Manifest` (a jsonb `Value` first would
            // build a second full tree). A manifest (up to 8 MiB) grows the connection's receive
            // buffer, and a pooled connection keeps that until it closes: `shrink_buffers` still
            // leaves the last large block referenced until the next read. So this connection is
            // closed rather than returned, also when the load is cancelled mid-read (the pool's
            // return path would drain the row into the buffer). One reconnect per cache miss, at
            // most `MANIFEST_LOADS` at a time. It is released before the parse.
            let mut conn = kernel.db.acquire().await?;
            conn.close_on_drop();
            let row: Option<String> = sqlx::query_scalar(
                "SELECT manifest::text FROM releases WHERE app_id = $1 AND release_id = $2
                    AND state IN ('validated', 'retired') AND manifest IS NOT NULL",
            )
            .bind(app)
            .bind(release)
            .fetch_optional(&mut *conn)
            .await?;
            drop(conn);
            row.map(|text| serde_json::from_str(&text).map_err(ApiError::internal))
                .transpose()
        })
        .await
    }

    /// The cached manifest for `key`, or `load`'s, run once however many callers miss together
    /// and only while a load slot is free.
    async fn get_or_load<F, Fut>(&self, key: Key, load: F) -> Result<Option<Arc<Manifest>>, ApiError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Option<Manifest>, ApiError>>,
    {
        if let Some(m) = self.cached(&key) {
            return Ok(Some(m));
        }
        let flight = lock(&self.flights).entry(key.clone()).or_default().clone();
        let _turn = flight.lock().await;
        // Dropped before `_turn`: the entry goes while this caller still holds the flight, so the
        // next caller for the key either waits here and then reads the cache, or starts afresh.
        let _leave = Leave {
            flights: &self.flights,
            key: &key,
            flight: &flight,
        };
        if let Some(m) = self.cached(&key) {
            return Ok(Some(m));
        }
        let _slot = self.loads.acquire().await.map_err(ApiError::internal)?;
        let Some(manifest) = load().await? else {
            return Ok(None);
        };
        manifest.validate_route_bounds().map_err(ApiError::internal)?;
        let bytes = estimated_bytes(&manifest);
        let manifest = Arc::new(manifest);
        lock(&self.inner).insert(key.clone(), manifest.clone(), bytes);
        Ok(Some(manifest))
    }

    fn cached(&self, key: &Key) -> Option<Arc<Manifest>> {
        lock(&self.inner).get(key)
    }
}

/// The guarded maps hold no invariant a panic could break halfway, so a poisoned lock is used as is.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Removes a release's flight entry when its load ends, by any path (cancelled included), unless
/// a later flight has replaced it.
struct Leave<'a> {
    flights: &'a Mutex<HashMap<Key, Arc<tokio::sync::Mutex<()>>>>,
    key: &'a Key,
    flight: &'a Arc<tokio::sync::Mutex<()>>,
}

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        let mut flights = lock(self.flights);
        if flights.get(self.key).is_some_and(|f| Arc::ptr_eq(f, self.flight)) {
            flights.remove(self.key);
        }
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{ByteLru, ManifestCache, lock};
    use crate::manifest::Manifest;

    fn manifest(release: &str) -> Manifest {
        Manifest {
            schema: 1,
            app: "app".into(),
            release: release.into(),
            base: format!("/_r/{release}/"),
            entry: "index.html".into(),
            files: Default::default(),
            routing: Default::default(),
            stable_paths: vec![],
            cache: vec![],
            cross_origin_resource: vec![],
        }
    }

    /// Two misses for one release run one load; another release loads (and an absent one
    /// answers) while that load is still waiting; nothing is left in flight afterwards.
    #[tokio::test]
    async fn concurrent_misses_share_one_load_and_other_releases_do_not_wait() {
        let cache = ManifestCache::default();
        let key = |r: &str| ("app".to_owned(), r.to_owned());
        let (count, open) = (AtomicUsize::new(0), tokio::sync::Semaphore::new(0));
        let slow = || async {
            count.fetch_add(1, Ordering::SeqCst);
            let _ = open.acquire().await;
            Ok(Some(manifest("a")))
        };
        // A regression (a second load waiting on the first) hangs here; fail instead.
        let joined = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                cache.get_or_load(key("a"), slow),
                cache.get_or_load(key("a"), slow),
                async {
                    let b = cache
                        .get_or_load(key("b"), || async { Ok(Some(manifest("b"))) })
                        .await;
                    assert_eq!(b.expect("load b").expect("manifest b present").release, "b");
                    let absent = cache.get_or_load(key("gone"), || async { Ok(None) }).await;
                    assert!(absent.expect("absent manifest lookup succeeds").is_none());
                    open.add_permits(1);
                }
            )
        });
        let (first, second, ()) = joined.await.expect("a load waited on another release");
        assert_eq!(count.load(Ordering::SeqCst), 1, "one load for both misses");
        assert_eq!(
            first
                .expect("first miss loads")
                .expect("first manifest present")
                .release,
            "a"
        );
        assert_eq!(
            second
                .expect("second miss loads")
                .expect("second manifest present")
                .release,
            "a"
        );
        assert!(lock(&cache.flights).is_empty());
    }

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

    #[tokio::test]
    async fn rejects_stored_manifest_exceeding_route_bounds_without_caching() {
        let cache = ManifestCache::default();
        let legacy_repeated: Manifest = serde_json::from_value(serde_json::json!({
            "schema": 1,
            "app": "app",
            "release": "old-repeat",
            "base": "/_r/old-repeat/",
            "entry": "index.html",
            "files": {},
            "routing": {
                "redirects": [{"from": "/<a>", "to": "/<a>".repeat(17), "status": 302}],
                "rewrites": []
            }
        }))
        .expect("deserialize legacy repeated redirect manifest");
        let key_repeat = ("app".to_owned(), "old-repeat".to_owned());
        let err = cache
            .get_or_load(key_repeat.clone(), || async { Ok(Some(legacy_repeated)) })
            .await
            .expect_err("legacy manifest with 17 placeholders must be rejected on load");
        assert_eq!(err.code, kernel::Code::Internal);
        assert!(
            cache.cached(&key_repeat).is_none(),
            "rejected manifest must not cache"
        );

        let legacy_long: Manifest = serde_json::from_value(serde_json::json!({
            "schema": 1,
            "app": "app",
            "release": "old-long",
            "base": "/_r/old-long/",
            "entry": "index.html",
            "files": {},
            "routing": {
                "redirects": [{"from": "/old", "to": format!("/{}", "a".repeat(512)), "status": 301}],
                "rewrites": []
            }
        }))
        .expect("deserialize legacy long redirect manifest");
        let key_long = ("app".to_owned(), "old-long".to_owned());
        let err = cache
            .get_or_load(key_long.clone(), || async { Ok(Some(legacy_long)) })
            .await
            .expect_err("legacy manifest over 512-byte target must be rejected on load");
        assert_eq!(err.code, kernel::Code::Internal);
        assert!(
            cache.cached(&key_long).is_none(),
            "rejected manifest must not cache"
        );

        let valid_key = ("app".to_owned(), "valid".to_owned());
        let loaded = cache
            .get_or_load(valid_key.clone(), || async { Ok(Some(manifest("valid"))) })
            .await
            .expect("valid stored manifest loads")
            .expect("manifest is present");
        assert_eq!(loaded.release, "valid");
        assert!(cache.cached(&valid_key).is_some());
    }
}
