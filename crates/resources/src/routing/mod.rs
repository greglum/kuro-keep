//! Model routing aliases with priority failover and weighted distribution.

pub mod admin;
pub mod health;
#[cfg(test)]
mod health_recovery_tests;
#[cfg(test)]
mod health_tests;
pub mod runtime;

use std::collections::HashSet;

use kernel::{ApiError, ApiResult, id::is_valid_id};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};

/// Route and resource IDs share a namespace. Acquire the same per-ID lock in both
/// create paths. Their later existence reads need a fresh snapshot after the lock
/// wait, even when the database defaults to a stronger isolation level.
pub(crate) async fn begin_shared_id_creation(
    db: &PgPool,
    id: &str,
) -> ApiResult<Transaction<'static, Postgres>> {
    let mut tx = db.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    sqlx::query(
        "SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended('route-resource-id:' || $1, 0))",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

const MAX_TARGETS_PER_ROUTE: usize = 10;
const MAX_TARGET_WEIGHT: i32 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteStrategy {
    Failover,
    Weighted,
    LowestLatency,
}

impl RouteStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Failover => "failover",
            Self::Weighted => "weighted",
            Self::LowestLatency => "lowest_latency",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "failover" => Some(Self::Failover),
            "weighted" => Some(Self::Weighted),
            "lowest_latency" => Some(Self::LowestLatency),
            _ => None,
        }
    }
}

fn default_weight() -> i32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteTarget {
    pub resource_id: String,
    #[serde(default = "default_weight")]
    pub weight: i32,
}

pub fn validate_targets(targets: &[RouteTarget]) -> ApiResult<()> {
    if targets.is_empty() || targets.len() > MAX_TARGETS_PER_ROUTE {
        return Err(ApiError::validation(format!(
            "targets must list 1 to {MAX_TARGETS_PER_ROUTE} model resources"
        ))
        .field("/targets"));
    }
    let mut seen = HashSet::new();
    for (i, target) in targets.iter().enumerate() {
        if !is_valid_id(&target.resource_id) {
            return Err(
                ApiError::validation("Each target resource_id must be a valid resource ID.")
                    .field(format!("/targets/{i}/resource_id")),
            );
        }
        if !seen.insert(target.resource_id.as_str()) {
            return Err(
                ApiError::validation(format!("Duplicate target resource '{}'.", target.resource_id))
                    .field(format!("/targets/{i}/resource_id")),
            );
        }
        if !(1..=MAX_TARGET_WEIGHT).contains(&target.weight) {
            return Err(ApiError::validation(format!(
                "Target weight must be between 1 and {MAX_TARGET_WEIGHT}."
            ))
            .field(format!("/targets/{i}/weight")));
        }
    }
    Ok(())
}
