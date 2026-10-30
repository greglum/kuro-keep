//! Crate state: client/pool cache keyed by resource revision, model admission semaphores,
//! and the tracker that owns every paid-operation task.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use kernel::{ApiError, Kernel};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::sync::Semaphore;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    config::ResourceConfig,
    model::{Provider, Wire},
};

#[derive(Clone)]
pub enum Client {
    Pool(PgPool),
    Model(Arc<Provider>),
}

/// Clients by (resource, revision), with the wire a model client was built for.
type Cache = HashMap<(String, i32), (Client, Option<Wire>)>;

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
}

pub type State = Arc<Shared>;

impl Shared {
    pub fn new(kernel: Kernel) -> State {
        let l = &kernel.config.limits;
        let slots = l.model_max_concurrency;
        let queue = slots + l.model_queue_depth;
        Arc::new(Self {
            clients: Mutex::new(HashMap::new()),
            queue: Arc::new(Semaphore::new(queue)),
            slots: Arc::new(Semaphore::new(slots)),
            tracker: TaskTracker::new(),
            shutdown: CancellationToken::new(),
            stall: Duration::from_secs(2),
            kernel,
        })
    }

    /// Pool for one SQL or vector revision. Built lazily; pools connect on first use.
    pub async fn client(
        &self,
        resource: &str,
        revision: i32,
        cfg: &ResourceConfig,
    ) -> Result<Client, ApiError> {
        let key = (resource.to_owned(), revision);
        if let Some((c, _)) = self.lock().get(&key) {
            return Ok(c.clone());
        }
        let client = match cfg {
            ResourceConfig::Sql(c) => Client::Pool(pool(&self.kernel, &c.database_url)?),
            ResourceConfig::Vector(c) => Client::Pool(pool(&self.kernel, &c.database_url)?),
            ResourceConfig::Model(_) => {
                return Err(ApiError::internal("model clients come from model_client"));
            }
        };
        Ok(self.store(key, client, None))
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
        if let Some((Client::Model(p), Some(w))) = self.lock().get(&key)
            && w == wire
        {
            return Ok(p.clone());
        }
        let provider =
            Arc::new(Provider::build(wire, timeout, &self.kernel.config.connection_secrets_dir).await?);
        match self.store(key, Client::Model(provider.clone()), Some(wire.clone())) {
            Client::Model(kept) => Ok(kept),
            Client::Pool(_) => Ok(provider),
        }
    }

    /// Cache a client built outside the lock and return the one to use. When a racing build
    /// already cached one for the same wire (always, for a pool), the first stays and the new
    /// one is dropped (a pool is closed); a model client built for a different wire replaces it.
    fn store(&self, key: (String, i32), client: Client, wire: Option<Wire>) -> Client {
        use std::collections::hash_map::Entry;
        let (dropped, kept) = {
            let mut map = self.lock();
            // A newer revision already cached means this one was retired; serve without caching.
            if map.keys().any(|(id, rev)| *id == key.0 && *rev > key.1) {
                return client;
            }
            match map.entry(key) {
                Entry::Occupied(e) if e.get().1 == wire => (client, e.get().0.clone()),
                Entry::Occupied(mut e) => {
                    e.insert((client.clone(), wire));
                    return client;
                }
                Entry::Vacant(e) => {
                    e.insert((client.clone(), wire));
                    return client;
                }
            }
        };
        if let Client::Pool(p) = dropped {
            self.tracker.spawn(async move { p.close().await });
        }
        kept
    }

    /// Drop cached clients for a resource after disable, revision or an edit of its
    /// connection. In-flight work keeps its own handle and finishes within its deadline; pools
    /// close once their connections return.
    pub fn retire(&self, resource: &str) {
        let retired: Vec<Client> = {
            let mut map = self.lock();
            let keys: Vec<_> = map.keys().filter(|(id, _)| id == resource).cloned().collect();
            keys.into_iter()
                .filter_map(|k| map.remove(&k))
                .map(|(c, _)| c)
                .collect()
        };
        for client in retired {
            if let Client::Pool(p) = client {
                self.tracker.spawn(async move { p.close().await });
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.clients.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn pool(kernel: &Kernel, url: &kernel::secret::SecretRef) -> Result<PgPool, ApiError> {
    let l = &kernel.config.limits;
    let secret = url.resolve().map_err(|e| {
        tracing::error!(error = %e, "resource credential unavailable");
        ApiError::new(kernel::Code::Unavailable)
    })?;
    PgPoolOptions::new()
        .max_connections(l.resource_pool_max)
        .acquire_timeout(Duration::from_secs(l.resource_pool_acquire_secs))
        .idle_timeout(Duration::from_secs(300))
        .connect_lazy(secret.expose())
        // The parse error can echo the URL, so log a fixed message instead.
        .map_err(|_| ApiError::internal("resource database URL is invalid"))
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
