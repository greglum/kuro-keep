//! Process-local cache of compiled guardrail policies for request hot paths.
//!
//! One query loads every enabled policy, compiles custom regexes once, and builds the ordered
//! (`priority, id`) lists each scope needs: global policies alone, and global plus app-scoped
//! policies for every app that has its own. Requests then share one `Arc<[PolicySpec]>` per
//! `(app, stage)` instead of querying and recompiling. A generation counter keeps a load that raced
//! an admin commit from installing a stale snapshot. Lockouts are never cached: `check_lock`
//! still reads `guardrail_locks` on every request.

use std::{
    collections::HashMap,
    future::Future,
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use kernel::{ApiError, ApiResult, Code};
use sqlx::PgPool;

use super::{
    engine::{EvalStage, PolicySpec},
    hits::PolicyRow,
};

const MAX_LOAD_ATTEMPTS: usize = 16;

/// Per-stage lists, indexed by [`slot`].
type Lists = [Arc<[PolicySpec]>; 2];

fn slot(stage: EvalStage) -> usize {
    match stage {
        EvalStage::Input => 0,
        EvalStage::Output => 1,
    }
}

#[derive(sqlx::FromRow)]
struct ScopedRow {
    app_id: Option<String>,
    #[sqlx(flatten)]
    policy: PolicyRow,
}

struct Snapshot {
    generation: u64,
    global: Lists,
    by_app: HashMap<String, Lists>,
}

impl Snapshot {
    /// `rows` arrive in `priority, id` order; each list keeps that order.
    fn build(generation: u64, rows: Vec<(Option<String>, PolicySpec)>) -> Self {
        let list = |scope: Option<&str>, stage: EvalStage| -> Arc<[PolicySpec]> {
            rows.iter()
                .filter(|(app, p)| p.stage.matches(stage) && (app.is_none() || app.as_deref() == scope))
                .map(|(_, p)| p.clone())
                .collect()
        };
        let lists = |scope: Option<&str>| -> Lists {
            [list(scope, EvalStage::Input), list(scope, EvalStage::Output)]
        };
        let mut by_app = HashMap::new();
        for app in rows.iter().filter_map(|(app, _)| app.as_deref()) {
            if !by_app.contains_key(app) {
                by_app.insert(app.to_owned(), lists(Some(app)));
            }
        }
        Self {
            generation,
            global: lists(None),
            by_app,
        }
    }

    fn select(&self, app_id: &str, stage: EvalStage) -> Arc<[PolicySpec]> {
        let lists = self.by_app.get(app_id).unwrap_or(&self.global);
        Arc::clone(&lists[slot(stage)])
    }
}

/// Enabled guardrail policies compiled once per policy version and shared across requests.
#[derive(Default)]
pub(crate) struct PolicyCache {
    generation: AtomicU64,
    snapshot: RwLock<Option<Arc<Snapshot>>>,
    load_lock: tokio::sync::Mutex<()>,
    loads: AtomicU64,
}

impl PolicyCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Drop the current snapshot so the next request reloads. Call after every committed (or
    /// possibly committed) write to `guardrail_policies`.
    pub(crate) fn invalidate(&self) {
        let mut slot = self.snapshot.write().unwrap_or_else(PoisonError::into_inner);
        self.generation.fetch_add(1, Ordering::AcqRel);
        *slot = None;
    }

    /// Enabled global plus `app_id`-scoped policies for `stage`, in `priority, id` order. Load
    /// errors propagate so callers fail closed.
    pub(crate) async fn policies(
        &self,
        db: &PgPool,
        app_id: &str,
        stage: EvalStage,
    ) -> ApiResult<Arc<[PolicySpec]>> {
        Ok(self.snapshot(db).await?.select(app_id, stage))
    }

    /// How many times this cache has read `guardrail_policies`.
    #[cfg(test)]
    pub(crate) fn loads(&self) -> u64 {
        self.loads.load(Ordering::Acquire)
    }

    fn current(&self) -> Option<Arc<Snapshot>> {
        let slot = self.snapshot.read().unwrap_or_else(PoisonError::into_inner);
        let generation = self.generation.load(Ordering::Acquire);
        slot.as_ref().filter(|s| s.generation == generation).cloned()
    }

    async fn snapshot(&self, db: &PgPool) -> ApiResult<Arc<Snapshot>> {
        self.snapshot_with(|generation| async move {
            let rows: Vec<ScopedRow> = sqlx::query_as(
                "SELECT id, display_name, app_id, stage, action, enabled, rules, hit_limit
                   FROM guardrail_policies
                  WHERE enabled
                  ORDER BY priority ASC, id ASC",
            )
            .fetch_all(db)
            .await?;
            self.loads.fetch_add(1, Ordering::AcqRel);
            let specs = rows
                .into_iter()
                .filter_map(|r| Some((r.app_id, r.policy.into_spec()?)))
                .collect();
            Ok(Snapshot::build(generation, specs))
        })
        .await
    }

    async fn snapshot_with<F, Fut>(&self, mut load: F) -> ApiResult<Arc<Snapshot>>
    where
        F: FnMut(u64) -> Fut,
        Fut: Future<Output = ApiResult<Snapshot>>,
    {
        if let Some(snap) = self.current() {
            return Ok(snap);
        }
        let _loading = self.load_lock.lock().await;
        for _ in 0..MAX_LOAD_ATTEMPTS {
            if let Some(snap) = self.current() {
                return Ok(snap);
            }
            let generation = self.generation.load(Ordering::Acquire);
            let snap = Arc::new(load(generation).await?);
            let mut slot = self.snapshot.write().unwrap_or_else(PoisonError::into_inner);
            // An invalidation since the query started means these rows may predate that commit;
            // discard and reload so the caller never observes a stale policy list.
            if self.generation.load(Ordering::Acquire) == generation {
                *slot = Some(Arc::clone(&snap));
                return Ok(snap);
            }
        }
        Err(ApiError::new(Code::Unavailable))
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
