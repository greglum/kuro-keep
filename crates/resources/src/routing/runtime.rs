//! Runtime resolution and weighted/failover ordering for model routing aliases.

use std::collections::{HashMap, HashSet};

use kernel::{ApiResult, authz::Operation};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use super::{RouteStrategy, RouteTarget};

#[derive(Debug, Clone)]
pub struct CandidatePlan {
    pub route_id: Option<String>,
    pub primary_revision: Option<i32>,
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
pub(crate) async fn resolve_authorized_candidates(
    db: &PgPool,
    app_id: &str,
    principal_id: Uuid,
    requested: &str,
) -> ApiResult<CandidatePlan> {
    let row: Option<(String, Json<Vec<RouteTarget>>)> = sqlx::query_as(
        "SELECT strategy, targets
           FROM model_routes
          WHERE id = $1
            AND enabled
            AND (app_id IS NULL OR app_id = $2)",
    )
    .bind(requested)
    .bind(app_id)
    .fetch_optional(db)
    .await?;

    let (route_id, strategy, raw_targets) = match row {
        Some((strategy_str, Json(targets))) if !targets.is_empty() => (
            Some(requested.to_owned()),
            RouteStrategy::parse(&strategy_str).unwrap_or(RouteStrategy::Failover),
            targets,
        ),
        _ => (
            None,
            RouteStrategy::Failover,
            vec![RouteTarget {
                resource_id: requested.to_owned(),
                weight: 100,
            }],
        ),
    };

    let ids: Vec<&str> = raw_targets.iter().map(|t| t.resource_id.as_str()).collect();
    let revisions = authorized_revisions(db, principal_id, app_id, &ids, Operation::ModelGenerate).await?;
    let mut authorized = Vec::with_capacity(raw_targets.len());
    let mut primary_revision = None;
    // Keep the route's own order (and any repeats); `ANY` returns neither.
    for t in raw_targets {
        if let Some(&rev) = revisions.get(&t.resource_id) {
            if route_id.is_none() && primary_revision.is_none() {
                primary_revision = Some(rev);
            }
            authorized.push(t);
        }
    }
    if authorized.is_empty() {
        return Ok(CandidatePlan {
            route_id,
            primary_revision: None,
            targets: Vec::new(),
        });
    }

    let ordered = match strategy {
        RouteStrategy::Failover => authorized.into_iter().map(|t| t.resource_id).collect(),
        RouteStrategy::Weighted => order_weighted(&authorized, rand::random::<u64>()),
    };

    Ok(CandidatePlan {
        route_id,
        primary_revision,
        targets: ordered,
    })
}

/// Current revision of each of `ids` that `principal_id` may use for `op` through `app_id`, in one
/// statement. Empty when the app is disabled or the caller lacks app access. The rule mirrors
/// `kernel::authz::authorize` (enabled app with user or group app access, enabled resource of the
/// operation's kind, app grant, and user or group grant); keep them in step. Admission still
/// re-authorizes the chosen target inside its reservation transaction.
async fn authorized_revisions(
    db: &PgPool,
    principal_id: Uuid,
    app_id: &str,
    ids: &[&str],
    op: Operation,
) -> ApiResult<HashMap<String, i32>> {
    let rows: Vec<(String, i32)> = sqlx::query_as(
        r#"
        SELECT r.id, r.current_revision
          FROM resources r
          JOIN apps a ON a.id = $2 AND a.enabled
          JOIN app_resource_grants ag ON ag.app_id = a.id AND ag.resource_id = r.id AND ag.operation = $4
         WHERE r.id = ANY($3) AND r.enabled AND r.kind = $5
           AND (EXISTS (SELECT 1 FROM user_app_access ua WHERE ua.app_id = a.id AND ua.principal_id = $1)
                OR EXISTS (SELECT 1 FROM group_members gm
                             JOIN group_app_access ga ON ga.group_id = gm.group_id
                            WHERE gm.principal_id = $1 AND ga.app_id = a.id))
           AND (EXISTS (SELECT 1 FROM user_resource_grants ug
                         WHERE ug.principal_id = $1 AND ug.resource_id = r.id AND ug.operation = $4)
                OR EXISTS (SELECT 1 FROM group_members gm
                             JOIN group_resource_grants gg ON gg.group_id = gm.group_id
                            WHERE gm.principal_id = $1 AND gg.resource_id = r.id AND gg.operation = $4))
        "#,
    )
    .bind(principal_id)
    .bind(app_id)
    .bind(ids)
    .bind(op.as_str())
    .bind(op.kind())
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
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
