//! Crate state: client/pool cache keyed by resource revision, model admission semaphores,
//! and the tracker that owns every paid-operation task.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use kernel::{
    ApiError, ApiResult, Code, Kernel,
    ratelimit::{BucketErr, TokenBuckets},
};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

const MAX_KEY_TPM_BUCKETS: usize = 10_000;

/// Refunds a provisional per-key TPM debit if the enclosing reservation transaction fails to
/// commit or is cancelled before `commit()` is called.
#[must_use = "callers must hold TpmDebit across the reservation transaction and call commit() after commit"]
pub struct TpmDebit {
    state: State,
    key_id: Uuid,
    cost: u64,
    committed: bool,
}

impl TpmDebit {
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for TpmDebit {
    fn drop(&mut self) {
        if !self.committed {
            self.state
                .key_tpm
                .refund(self.key_id, self.cost, std::time::Instant::now());
        }
    }
}

use crate::{
    config::ResourceConfig,
    model::{Provider, Wire},
};

#[derive(Clone)]
pub enum Client {
    /// A vector store.
    Pool(PgPool),
    /// A SQL resource on its engine.
    Sql(crate::sql::Pool),
    Model(Arc<Provider>),
}

/// Clients by (resource, revision), with the wire a model client was built for and when each was
/// last used, and a generation per resource that [`Shared::retire`] bumps. A client built from
/// state read before a retire (a key file since rotated, say) is served once but never cached.
/// Caching a revision drops the resource's older revisions, and at most `pool_cap` pools (SQL
/// and vector) stay cached, the least recently used dropped first, so cached pools hold at most
/// `resource_pools_max` x `resource_pool_max` connections. A dropped pool that a request still
/// holds keeps its connections until that request ends, bounded by the request deadline.
#[derive(Default)]
struct Cache {
    clients: HashMap<(String, i32), (Client, Option<Wire>, u64)>,
    generations: HashMap<String, u64>,
    tick: u64,
    pool_cap: usize,
}

fn is_pool(c: &Client) -> bool {
    matches!(c, Client::Pool(_) | Client::Sql(_))
}

impl Cache {
    fn new(pool_cap: usize) -> Self {
        Self {
            pool_cap,
            ..Self::default()
        }
    }

    fn generation(&self, resource: &str) -> u64 {
        self.generations.get(resource).copied().unwrap_or(0)
    }

    fn bump(&mut self, resource: &str) {
        *self.generations.entry(resource.to_owned()).or_insert(0) += 1;
    }

    /// A cached client and its wire, marked as just used.
    fn get(&mut self, key: &(String, i32)) -> Option<(Client, Option<Wire>)> {
        self.tick += 1;
        let tick = self.tick;
        self.clients.get_mut(key).map(|e| {
            e.2 = tick;
            (e.0.clone(), e.1.clone())
        })
    }

    /// The decision behind [`Shared::store`]: the client to use, and the ones to close.
    fn put(
        &mut self,
        key: (String, i32),
        generation: u64,
        client: Client,
        wire: Option<Wire>,
    ) -> (Client, Vec<Client>) {
        // Retired since the build began, or a newer revision is cached: serve without caching.
        if self.generation(&key.0) != generation
            || self.clients.keys().any(|(id, rev)| *id == key.0 && *rev > key.1)
        {
            return (client, Vec::new());
        }
        self.tick += 1;
        if let Some(e) = self.clients.get_mut(&key) {
            e.2 = self.tick;
            if e.1 == wire {
                return (e.0.clone(), vec![client]);
            }
            *e = (client.clone(), wire, self.tick);
            return (client, Vec::new());
        }
        // Older revisions of this resource are superseded.
        let mut gone: Vec<(String, i32)> = self
            .clients
            .keys()
            .filter(|(id, rev)| *id == key.0 && *rev < key.1)
            .cloned()
            .collect();
        let pooled = is_pool(&client);
        self.clients.insert(key, (client.clone(), wire, self.tick));
        let mut closed: Vec<Client> = gone
            .drain(..)
            .filter_map(|k| self.clients.remove(&k))
            .map(|e| e.0)
            .collect();
        if pooled {
            while self.clients.values().filter(|e| is_pool(&e.0)).count() > self.pool_cap {
                let Some(oldest) = self
                    .clients
                    .iter()
                    .filter(|(_, e)| is_pool(&e.0))
                    .min_by_key(|(_, e)| e.2)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                closed.extend(self.clients.remove(&oldest).map(|e| e.0));
            }
        }
        (client, closed)
    }
}

pub struct Shared {
    pub kernel: Kernel,
    clients: Mutex<Cache>,
    /// Admitted model work: running plus queued (`model_max_concurrency + model_queue_depth`).
    pub queue: Arc<Semaphore>,
    /// Running model calls (`model_max_concurrency`).
    pub slots: Arc<Semaphore>,
    /// Owns every paid-operation owner task; shutdown closes and waits on it.
    pub tracker: TaskTracker,
    /// Cancelled at shutdown after the grace period; owners then record `unresolved`.
    pub shutdown: CancellationToken,
    /// How long one SSE event may wait on a full client buffer before the stream is cancelled.
    pub stall: Duration,
    /// Per-API-key sliding token-per-minute buckets checked at paid admission.
    pub key_tpm: TokenBuckets<Uuid>,
    /// Bounds concurrent pgvector writer connections under `resource_pool_max`.
    pub writer_slots: Arc<Semaphore>,
    /// Bounds concurrent upstream MCP discoveries (`mcp_discovery`).
    pub mcp_discoveries: Arc<Semaphore>,
    /// Bounds concurrent upstream MCP `tools/call` exchanges (`mcp::upstream_call`).
    pub mcp_upstream_calls: Arc<Semaphore>,
    /// Bounds concurrent outbound `POST /api/v1/admin/connections/{id}/test` probes.
    pub connection_probes: Arc<Semaphore>,
    /// Bounded monotonic Prometheus counters scoped to this server instance.
    pub metrics: Arc<crate::process_metrics::ProcessMetrics>,
    /// Optional OTLP/HTTP JSON GenAI exporter handle scoped to this server instance.
    pub telemetry: Arc<crate::telemetry::Telemetry>,
    /// Compiled enabled guardrail policies; admin writes invalidate it after commit.
    pub(crate) guardrail_cache: crate::guardrails::cache::PolicyCache,
    /// Passive per-target circuit breaker and EWMA latency. Process-local, not durable.
    pub target_health: crate::routing::health::TargetHealth,
}

pub type State = Arc<Shared>;

impl Shared {
    #[cfg(test)]
    pub fn new(kernel: Kernel) -> State {
        Self::with_telemetry(kernel, crate::telemetry::Telemetry::disabled())
    }

    pub fn with_telemetry(kernel: Kernel, telemetry: Arc<crate::telemetry::Telemetry>) -> State {
        let l = &kernel.config.limits;
        let slots = l.model_max_concurrency;
        let queue = slots + l.model_queue_depth;
        let writer_slots = usize::try_from(l.resource_pool_max).unwrap_or(4).clamp(1, 8);
        Arc::new(Self {
            clients: Mutex::new(Cache::new(l.resource_pools_max)),
            queue: Arc::new(Semaphore::new(queue)),
            slots: Arc::new(Semaphore::new(slots)),
            tracker: TaskTracker::new(),
            shutdown: CancellationToken::new(),
            stall: l.stream_stall,
            key_tpm: TokenBuckets::new(MAX_KEY_TPM_BUCKETS, std::time::Duration::from_secs(60)),
            writer_slots: Arc::new(Semaphore::new(writer_slots)),
            mcp_discoveries: Arc::new(Semaphore::new(crate::mcp_discovery::MAX_CONCURRENT)),
            mcp_upstream_calls: Arc::new(Semaphore::new(crate::mcp::UPSTREAM_CALLS)),
            connection_probes: Arc::new(Semaphore::new(crate::connection::probe::MAX_CONCURRENT)),
            metrics: Arc::new(crate::process_metrics::ProcessMetrics::new()),
            telemetry,
            guardrail_cache: crate::guardrails::cache::PolicyCache::new(),
            target_health: crate::routing::health::TargetHealth::new(),
            kernel,
        })
    }

    /// Debit an API key's token-per-minute bucket provisionally; callers must call `commit()`
    /// after the enclosing reservation transaction commits so failed commits refund capacity.
    pub fn debit_key_tpm(
        self: &Arc<Self>,
        key_id: Uuid,
        tpm: i32,
        est_tokens: i64,
    ) -> ApiResult<Option<TpmDebit>> {
        let cap = tpm.max(1).unsigned_abs();
        let cost = est_tokens.max(0).unsigned_abs();
        match self
            .key_tpm
            .take_n(key_id, cost, cap, cap, std::time::Instant::now())
        {
            Ok(()) => Ok((cost > 0).then(|| TpmDebit {
                state: self.clone(),
                key_id,
                cost,
                committed: false,
            })),
            Err(BucketErr::ExceedsCap) => Err(ApiError::validation(
                "Request token estimate exceeds this API key's tpm_limit.",
            )
            .field("/max_tokens")
            .fix("Lower max_tokens or input length, or raise this API key's tpm_limit.")),
            Err(BucketErr::RetryAfter(secs)) => Err(ApiError::with_message(
                Code::AllowanceExhausted,
                "Tokens-per-minute limit exceeded for this API key.",
            )
            .retry_after(secs)
            .fix("Wait for the Retry-After window or raise this API key's tpm_limit.")),
        }
    }

    /// Pool for one SQL or vector revision. Built lazily; pools connect on first use. A pool is
    /// built only after its `database_url` passes `check_database_ref` (a stored revision saved
    /// before that rule answers `503` with the fixed message) and its database host passes the
    /// check in `sql::host`.
    pub async fn client(
        &self,
        resource: &str,
        revision: i32,
        cfg: &ResourceConfig,
    ) -> Result<Client, ApiError> {
        let key = (resource.to_owned(), revision);
        let generation = {
            let mut cache = self.lock();
            if let Some((c, _)) = cache.get(&key) {
                return Ok(c);
            }
            cache.generation(resource)
        };
        for r in cfg.database_refs() {
            crate::sql::database_ref::check(r, &self.kernel)
                .await
                .map_err(|why| {
                    tracing::error!(resource, revision, "stored database_url is out of scope");
                    ApiError::with_message(kernel::Code::Unavailable, why)
                })?;
        }
        cfg.check_database_ref(&self.kernel).await.map_err(|_| {
            tracing::error!(resource, revision, "stored database_url is a reserved secret");
            ApiError::with_message(kernel::Code::Unavailable, crate::config::RESERVED_SECRET)
        })?;
        let client = match cfg {
            ResourceConfig::Sql(c) => Client::Sql(
                crate::sql::connect(&self.kernel, c, self.kernel.config.limits.resource_pool_max).await?,
            ),
            ResourceConfig::Vector(c) => match c.pgvector() {
                Some((url, _)) => Client::Pool(
                    crate::sql::pg_pool(&self.kernel, url, self.kernel.config.limits.resource_pool_max)
                        .await?,
                ),
                None => return Err(ApiError::internal("a store vector resource has no pool")),
            },
            ResourceConfig::Model(_) => {
                return Err(ApiError::internal("model clients come from model_client"));
            }
        };
        Ok(self.store(key, generation, client, None))
    }

    /// Provider for one model revision and the wire it resolved to at admission. A cached
    /// client built for a different wire (its connection was edited) is replaced.
    pub async fn model_client(
        &self,
        resource: &str,
        revision: i32,
        wire: &Wire,
        timeout: Duration,
    ) -> Result<Arc<Provider>, ApiError> {
        let key = (resource.to_owned(), revision);
        // Read before the build, which reads the credential: a retire during the build (a
        // connection edit after a key rotation) keeps this client out of the cache.
        let generation = {
            let mut cache = self.lock();
            if let Some((Client::Model(p), Some(w))) = cache.get(&key)
                && w == *wire
            {
                return Ok(p);
            }
            cache.generation(resource)
        };
        let provider =
            Arc::new(Provider::build(wire, timeout, &self.kernel.config.connection_secrets_dir).await?);
        match self.store(
            key,
            generation,
            Client::Model(provider.clone()),
            Some(wire.clone()),
        ) {
            Client::Model(kept) => Ok(kept),
            Client::Pool(_) | Client::Sql(_) => Ok(provider),
        }
    }

    /// Cache a client built outside the lock and return the one to use. When a racing build
    /// already cached one for the same wire (always, for a pool), the first stays and the new
    /// one is dropped; a model client built for a different wire replaces it. A client built
    /// under an older `generation` is returned without being cached. Superseded revisions and
    /// pools past the cap are dropped (see [`Self::retire`]) and close once their connections return.
    fn store(&self, key: (String, i32), generation: u64, client: Client, wire: Option<Wire>) -> Client {
        let (kept, dropped) = self.lock().put(key, generation, client, wire);
        drop(dropped);
        kept
    }

    /// Drop cached clients for a resource after disable, revision or an edit of its
    /// connection, and bump its generation so a build already under way is not cached. In-flight
    /// work keeps its own handle and finishes within its deadline; a pool's connections close when its
    /// last handle drops. The cache drops its handles rather than calling a pool's `close()`, which
    /// refuses every later acquire at once and would fail a request that took the pool before
    /// eviction and acquires after it (a vector search acquires after its paid embedding).
    pub fn retire(&self, resource: &str) {
        let retired: Vec<Client> = {
            let mut cache = self.lock();
            cache.bump(resource);
            let map = &mut cache.clients;
            let keys: Vec<_> = map.keys().filter(|(id, _)| id == resource).cloned().collect();
            keys.into_iter()
                .filter_map(|k| map.remove(&k))
                .map(|(c, _, _)| c)
                .collect()
        };
        drop(retired);
    }

    /// Retire cached clients for `resource` and clear any tripped circuit or latency history.
    pub fn retire_and_reset_health(&self, resource: &str) {
        self.retire(resource);
        self.target_health.reset(resource);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.clients.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A loggable description of a database error: the SQLSTATE or the error kind, never the
/// message text, which can carry values from the statement.
pub fn db_kind(e: &sqlx::Error) -> String {
    match e {
        sqlx::Error::Database(d) => format!("sqlstate {}", d.code().unwrap_or_default()),
        sqlx::Error::RowNotFound => "row_not_found".into(),
        sqlx::Error::PoolTimedOut => "pool_timed_out".into(),
        sqlx::Error::PoolClosed => "pool_closed".into(),
        sqlx::Error::Io(_) => "io".into(),
        sqlx::Error::Tls(_) => "tls".into(),
        sqlx::Error::Protocol(_) => "protocol".into(),
        sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_) => "decode".into(),
        _ => "other".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool() -> Client {
        Client::Pool(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://unused@127.0.0.1:1/x")
                .expect("lazy pool"),
        )
    }

    /// A client built before a retire (it may hold a rotated-out key) is served but not cached.
    #[tokio::test]
    async fn a_build_that_spans_a_retire_is_not_cached() {
        let mut cache = Cache::new(8);
        let key = ("res".to_owned(), 1);
        let before = cache.generation("res");
        cache.bump("res");
        let (_, dropped) = cache.put(key.clone(), before, pool(), None);
        assert!(dropped.is_empty());
        assert!(cache.clients.is_empty(), "stale build cached");
        let (_, dropped) = cache.put(key, cache.generation("res"), pool(), None);
        assert!(dropped.is_empty());
        assert_eq!(cache.clients.len(), 1, "a build after the retire is cached");
    }

    /// Cached pools stay within the cap, the least recently used closing first, and a newer
    /// revision closes the older one.
    #[tokio::test]
    async fn cached_pools_are_capped_and_superseded_revisions_close() {
        let mut cache = Cache::new(2);
        let key = |id: &str, rev| (id.to_owned(), rev);
        for id in ["a", "b"] {
            assert!(cache.put(key(id, 1), 0, pool(), None).1.is_empty());
        }
        assert!(cache.get(&key("a", 1)).is_some());
        let (_, closed) = cache.put(key("c", 1), 0, pool(), None);
        assert_eq!(closed.len(), 1);
        assert!(
            !cache.clients.contains_key(&key("b", 1)),
            "b was least recently used"
        );
        let (_, closed) = cache.put(key("a", 2), 0, pool(), None);
        assert_eq!(closed.len(), 1);
        let mut kept: Vec<_> = cache.clients.keys().cloned().collect();
        kept.sort();
        assert_eq!(kept, [key("a", 2), key("c", 1)]);
    }
}
