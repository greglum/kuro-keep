//! Compiled guardrail policies, checked against a PostgreSQL generation before reuse.

#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use kernel::{ApiError, ApiResult, Code};
use sqlx::{FromRow, PgPool, Row};

use super::{
    engine::{EvalStage, PolicySpec},
    hits::PolicyRow,
};

const MAX_CACHED_APPS: usize = 256;

type GlobalPolicies = Arc<HashMap<String, PolicySpec>>;

#[derive(Clone, Debug)]
pub(crate) struct AppPolicies {
    pub input: Arc<[PolicySpec]>,
    pub output: Arc<[PolicySpec]>,
}

#[derive(Default)]
struct Version {
    generation: i64,
    globals: Option<GlobalPolicies>,
    apps: BTreeMap<String, AppPolicies>,
}

struct LoadedPolicies {
    generation: i64,
    globals: GlobalPolicies,
    policies: AppPolicies,
}

#[derive(Default)]
pub(crate) struct PolicyCache {
    version: Mutex<Version>,
    load_lock: tokio::sync::Mutex<()>,
    #[cfg(test)]
    loads: AtomicU64,
}

impl PolicyCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) async fn for_app(&self, db: &PgPool, app_id: &str) -> ApiResult<AppPolicies> {
        let generation: i64 =
            sqlx::query_scalar("SELECT generation FROM guardrail_policy_generation WHERE id = 1")
                .fetch_optional(db)
                .await?
                .ok_or_else(|| ApiError::new(Code::Unavailable))?;
        self.for_app_at(db, app_id, generation).await
    }

    /// Enabled global and app policies in priority and ID order. Read errors refuse the request.
    pub(crate) async fn for_app_at(
        &self,
        db: &PgPool,
        app_id: &str,
        generation: i64,
    ) -> ApiResult<AppPolicies> {
        if let Some(policies) = self.version(generation)?.apps.get(app_id) {
            return Ok(policies.clone());
        }

        self.load_missing(db, app_id).await
    }

    async fn load_missing(&self, db: &PgPool, app_id: &str) -> ApiResult<AppPolicies> {
        let _loading = self.load_lock.lock().await;
        // The first lookup records the generation we saw. It can only advance while we wait,
        // so an entry published by another waiter is at least as new as our original read.
        if let Some(policies) = self
            .version
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .apps
            .get(app_id)
        {
            return Ok(policies.clone());
        }
        let loaded = self.load(db, app_id).await?;
        self.publish(app_id, loaded)
    }

    /// Remember a newer generation as soon as it is seen, even if loading its policies fails.
    fn version(&self, generation: i64) -> ApiResult<MutexGuard<'_, Version>> {
        let mut version = self.version.lock().unwrap_or_else(PoisonError::into_inner);
        if generation < version.generation {
            return Err(ApiError::new(Code::Unavailable));
        }
        if generation > version.generation {
            *version = Version {
                generation,
                ..Version::default()
            };
        }
        Ok(version)
    }

    async fn load(&self, db: &PgPool, app_id: &str) -> ApiResult<LoadedPolicies> {
        // The left join returns the generation even with no policies. A single statement keeps
        // the generation and policy rows in the same snapshot.
        let rows = sqlx::query(
            "SELECT g.generation, p.id, p.display_name, p.app_id, p.stage, p.action,
                    p.enabled, p.rules, p.hit_limit
               FROM guardrail_policy_generation g
               LEFT JOIN guardrail_policies p ON p.enabled AND (p.app_id IS NULL OR p.app_id = $1)
              WHERE g.id = 1
              ORDER BY p.priority, p.id",
        )
        .bind(app_id)
        .fetch_all(db)
        .await?;
        #[cfg(test)]
        self.loads.fetch_add(1, Ordering::Relaxed);

        let generation = rows
            .first()
            .ok_or_else(|| ApiError::new(Code::Unavailable))?
            .try_get("generation")?;
        let globals = self.version(generation)?.globals.clone();
        let mut new_globals = HashMap::new();
        let mut specs = Vec::with_capacity(rows.len());
        for row in &rows {
            let Some(id) = row.try_get::<Option<&str>, _>("id")? else {
                continue;
            };
            let is_global = row.try_get::<Option<&str>, _>("app_id")?.is_none();
            let spec = if let Some(globals) = globals.as_ref().filter(|_| is_global) {
                globals
                    .get(id)
                    .ok_or_else(|| ApiError::new(Code::Unavailable))?
                    .clone()
            } else {
                let spec = PolicyRow::from_row(row)?.into_spec()?;
                if is_global {
                    new_globals.insert(id.to_owned(), spec.clone());
                }
                spec
            };
            specs.push(spec);
        }
        let for_stage = |stage| {
            specs
                .iter()
                .filter(|spec| spec.stage.matches(stage))
                .cloned()
                .collect()
        };
        Ok(LoadedPolicies {
            generation,
            globals: globals.unwrap_or_else(|| Arc::new(new_globals)),
            policies: AppPolicies {
                input: for_stage(EvalStage::Input),
                output: for_stage(EvalStage::Output),
            },
        })
    }

    fn publish(&self, app_id: &str, loaded: LoadedPolicies) -> ApiResult<AppPolicies> {
        let mut version = self.version(loaded.generation)?;
        version.globals = Some(loaded.globals);
        if version.apps.len() == MAX_CACHED_APPS {
            version.apps.pop_first();
        }
        version.apps.insert(app_id.to_owned(), loaded.policies.clone());
        Ok(loaded.policies)
    }

    /// Number of full policy reads, excluding generation checks.
    #[cfg(test)]
    pub(crate) fn loads(&self) -> u64 {
        self.loads.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
