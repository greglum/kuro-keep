//! Runtime resolution and weighted/failover ordering for model routing aliases.

use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

use kernel::{ApiResult, authz::Operation};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use super::health::TargetHealth;
use super::{RouteStrategy, RouteTarget};

#[derive(Debug, Clone)]
pub struct CandidatePlan {
    pub route_id: Option<String>,
    pub primary_revision: Option<i32>,
    pub strategy: Option<RouteStrategy>,
    pub targets: Vec<String>,
}

/// Authorized model routing alias metadata (transport-neutral).
#[derive(Debug, Clone)]
pub(crate) struct AuthorizedRoute {
    pub id: String,
    pub strategy: String,
    pub created: i64,
}

#[derive(sqlx::FromRow)]
struct RouteRow {
    id: String,
    strategy: String,
    targets: Json<Vec<RouteTarget>>,
    created: i64,
}

/// Resolve candidate model targets for `requested` (a route alias or direct resource ID),
/// retaining only targets authorized for `(principal_id, app_id, ModelGenerate)` BEFORE
/// applying weighted primary selection so ungranted targets never skew weights or trigger
/// input guardrails.
/// The grant rule mirrors `kernel::authz::authorize`. Admission still re-authorizes the chosen
/// target inside its reservation transaction.
pub(crate) async fn resolve_authorized_candidates(
    db: &PgPool,
    app_id: &str,
    principal_id: Uuid,
    requested: &str,
) -> ApiResult<CandidatePlan> {
    type ResolutionRow = (
        Option<String>,
        Option<Json<Vec<RouteTarget>>>,
        Json<HashMap<String, i32>>,
    );
    let op = Operation::ModelGenerate;
    let (strategy, targets, Json(revisions)): ResolutionRow = sqlx::query_as(
        r#"
        WITH route AS (
            SELECT strategy, targets
              FROM model_routes
             WHERE id = $3
               AND enabled
               AND (app_id IS NULL OR app_id = $2)
               AND CASE WHEN jsonb_typeof(targets) = 'array'
                        THEN jsonb_array_length(targets) > 0 ELSE false END
        ),
        candidates AS (
            SELECT DISTINCT elem->>'resource_id' AS resource_id
              FROM route, jsonb_array_elements(route.targets) AS elem
             WHERE elem->>'resource_id' IS NOT NULL
            UNION
            SELECT $3 WHERE NOT EXISTS (SELECT 1 FROM route)
        ),
        auth_revs AS (
            SELECT r.id, r.current_revision
              FROM candidates c
              JOIN resources r ON r.id = c.resource_id
              JOIN apps a ON a.id = $2 AND a.enabled
              JOIN app_resource_grants ag ON ag.app_id = a.id AND ag.resource_id = r.id AND ag.operation = $4
             WHERE r.enabled AND r.kind = $5
               AND (EXISTS (SELECT 1 FROM user_app_access ua WHERE ua.app_id = a.id AND ua.principal_id = $1)
                    OR EXISTS (SELECT 1 FROM group_members gm
                                 JOIN group_app_access ga ON ga.group_id = gm.group_id
                                WHERE gm.principal_id = $1 AND ga.app_id = a.id))
               AND (EXISTS (SELECT 1 FROM user_resource_grants ug
                             WHERE ug.principal_id = $1 AND ug.resource_id = r.id AND ug.operation = $4)
                    OR EXISTS (SELECT 1 FROM group_members gm
                                 JOIN group_resource_grants gg ON gg.group_id = gm.group_id
                                WHERE gm.principal_id = $1 AND gg.resource_id = r.id AND gg.operation = $4))
        )
        SELECT (SELECT strategy FROM route),
               (SELECT targets FROM route),
               COALESCE((SELECT jsonb_object_agg(id, current_revision) FROM auth_revs), '{}'::jsonb)
        "#,
    )
    .bind(principal_id)
    .bind(app_id)
    .bind(requested)
    .bind(op.as_str())
    .bind(op.kind())
    .fetch_one(db)
    .await?;

    let Some(Json(mut targets)) = targets else {
        let primary_revision = revisions.get(requested).copied();
        return Ok(CandidatePlan {
            route_id: None,
            primary_revision,
            strategy: None,
            targets: primary_revision
                .map(|_| requested.to_owned())
                .into_iter()
                .collect(),
        });
    };

    // Filter the original list so route order and repeats still count in primary selection.
    targets.retain(|t| revisions.contains_key(&t.resource_id));
    let strategy = strategy.as_deref().and_then(RouteStrategy::parse);
    let targets = if strategy == Some(RouteStrategy::Weighted) && !targets.is_empty() {
        order_weighted(&targets, rand::random::<u64>())
    } else {
        targets.into_iter().map(|t| t.resource_id).collect()
    };
    Ok(CandidatePlan {
        route_id: Some(requested.to_owned()),
        primary_revision: None,
        strategy,
        targets,
    })
}

/// Put open circuits behind closed and half-open targets. `lowest_latency` also sorts the
/// eligible prefix by ascending EWMA, with unmeasured targets first so a cold target is probed.
/// Open targets stay in route order as the tail, including when every target is open.
pub(crate) fn order_targets(
    strategy: Option<RouteStrategy>,
    targets: &[String],
    health: &TargetHealth,
    now: Instant,
) -> Vec<String> {
    let snaps = health.snapshot_for_ordering(targets, now);
    let mut indexed: Vec<(usize, &str, super::health::OrderingSnapshot)> = targets
        .iter()
        .enumerate()
        .zip(snaps)
        .map(|((idx, id), snap)| (idx, id.as_str(), snap))
        .collect();
    indexed.sort_by(|a, b| {
        a.2.defer_to_tail.cmp(&b.2.defer_to_tail).then_with(|| {
            if a.2.defer_to_tail || strategy != Some(RouteStrategy::LowestLatency) {
                a.0.cmp(&b.0)
            } else {
                cmp_ewma(a.2.ewma_ms, b.2.ewma_ms).then(a.0.cmp(&b.0))
            }
        })
    });
    indexed.into_iter().map(|(_, id, _)| id.to_owned()).collect()
}

fn cmp_ewma(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(x), Some(y)) => x.total_cmp(&y),
    }
}

fn order_weighted(targets: &[RouteTarget], roll: u64) -> Vec<String> {
    let total: u64 = targets
        .iter()
        .map(|t| u64::from(u32::try_from(t.weight.max(1)).unwrap_or(1)))
        .sum();
    let mut rem = roll % total.max(1);
    let mut primary = 0usize;
    for (i, t) in targets.iter().enumerate() {
        let w = u64::from(u32::try_from(t.weight.max(1)).unwrap_or(1));
        if rem < w {
            primary = i;
            break;
        }
        rem -= w;
    }
    let mut out = Vec::with_capacity(targets.len());
    out.push(targets[primary].resource_id.clone());
    for (i, t) in targets.iter().enumerate() {
        if i != primary {
            out.push(t.resource_id.clone());
        }
    }
    out
}

pub(crate) async fn list_authorized_routes(
    db: &PgPool,
    app_id: &str,
    authorized_models: &[String],
) -> ApiResult<Vec<AuthorizedRoute>> {
    if authorized_models.is_empty() {
        return Ok(Vec::new());
    }
    let allowed: HashSet<&str> = authorized_models.iter().map(String::as_str).collect();
    let rows: Vec<RouteRow> = sqlx::query_as(
        "SELECT id, strategy, targets, extract(epoch FROM created_at)::bigint AS created
           FROM model_routes
          WHERE enabled AND (app_id IS NULL OR app_id = $1)
          ORDER BY id ASC",
    )
    .bind(app_id)
    .fetch_all(db)
    .await?;

    let mut items = Vec::new();
    for r in rows {
        if r.targets
            .0
            .iter()
            .any(|t| allowed.contains(t.resource_id.as_str()))
        {
            items.push(AuthorizedRoute {
                id: r.id,
                strategy: r.strategy,
                created: r.created,
            });
        }
    }
    Ok(items)
}

#[cfg(test)]
#[path = "authz_parity_tests.rs"]
mod authz_parity_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weighted_pick_puts_selected_target_first_with_fallbacks() {
        let targets = vec![
            RouteTarget {
                resource_id: "m1".into(),
                weight: 10,
            },
            RouteTarget {
                resource_id: "m2".into(),
                weight: 30,
            },
        ];
        assert_eq!(order_weighted(&targets, 5), vec!["m1", "m2"]);
        assert_eq!(order_weighted(&targets, 25), vec!["m2", "m1"]);
    }
}
