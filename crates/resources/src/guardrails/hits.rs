//! Guardrail policy loading, lockout checks, hit aggregation, and transactional recording.

use std::collections::{HashMap, HashSet};

use kernel::{
    ApiError, ApiResult, Code,
    audit::{self, Event},
};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use super::engine::{
    EvalStage, GuardrailAction, GuardrailRule, GuardrailStage, HitLimit, PolicySpec, RuleHit,
};
use crate::process_metrics::ProcessMetrics;

#[derive(sqlx::FromRow)]
pub(super) struct PolicyRow {
    id: String,
    display_name: String,
    stage: String,
    action: String,
    enabled: bool,
    rules: Json<Vec<GuardrailRule>>,
    hit_limit: Option<Json<HitLimit>>,
}

impl PolicyRow {
    pub(super) fn into_spec(self) -> ApiResult<PolicySpec> {
        let stage = GuardrailStage::parse(&self.stage)
            .ok_or_else(|| ApiError::internal("invalid stored guardrail stage"))?;
        let action = GuardrailAction::parse(&self.action)
            .ok_or_else(|| ApiError::internal("invalid stored guardrail action"))?;
        let spec = PolicySpec::new(
            self.id,
            self.display_name,
            stage,
            action,
            self.enabled,
            self.rules.0,
            self.hit_limit.map(|h| h.0),
        );
        if spec.rules.iter().enumerate().any(|(idx, rule)| {
            matches!(rule, GuardrailRule::Regex { .. }) && spec.compiled_regex(idx).is_none()
        }) {
            return Err(ApiError::internal("invalid stored guardrail regex"));
        }
        Ok(spec)
    }
}

pub(crate) struct HitContext<'a> {
    pub request_id: Uuid,
    pub app_id: &'a str,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub stage: EvalStage,
}

pub(super) async fn check_lock_and_generation(
    db: &PgPool,
    principal_id: Uuid,
    app_id: &str,
) -> ApiResult<i64> {
    let (generation, lock_reason): (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT (SELECT generation FROM guardrail_policy_generation WHERE id = 1) AS generation,
                (SELECT reason FROM guardrail_locks
                  WHERE principal_id = $1 AND app_id = $2
                    AND cleared_at IS NULL AND locked_until > now()
                  ORDER BY locked_until DESC LIMIT 1) AS lock_reason",
    )
    .bind(principal_id)
    .bind(app_id)
    .fetch_one(db)
    .await?;
    if let Some(reason) = lock_reason {
        return Err(ApiError::with_message(Code::Forbidden, reason).field("guardrail_lock"));
    }
    generation.ok_or_else(|| ApiError::new(Code::Unavailable))
}

pub(crate) async fn load_policies(
    db: &PgPool,
    app_id: Option<&str>,
    stage: EvalStage,
) -> ApiResult<Vec<PolicySpec>> {
    let rows: Vec<PolicyRow> = sqlx::query_as(
        "SELECT id, display_name, stage, action, enabled, rules, hit_limit
           FROM guardrail_policies
          WHERE enabled
            AND ($1::text IS NULL OR app_id IS NULL OR app_id = $1)
            AND (stage = $2 OR stage = 'both')
          ORDER BY priority ASC, id ASC",
    )
    .bind(app_id)
    .bind(stage.as_str())
    .fetch_all(db)
    .await?;
    rows.into_iter().map(PolicyRow::into_spec).collect()
}

/// Aggregate hits by `(policy_id, rule_kind, action)`, summing `match_count` so one
/// request/response stage writes one audit/lockout row per rule across all inspected parts.
pub(super) fn aggregate_hits(hits: &[RuleHit]) -> Vec<RuleHit> {
    let mut out: Vec<RuleHit> = Vec::new();
    for h in hits {
        if let Some(existing) = out
            .iter_mut()
            .find(|e| e.policy_id == h.policy_id && e.rule_kind == h.rule_kind && e.action == h.action)
        {
            existing.match_count = existing.match_count.saturating_add(h.match_count);
        } else {
            out.push(h.clone());
        }
    }
    out
}

pub(crate) async fn record_hits_and_enforce_locks(
    db: &PgPool,
    metrics: &ProcessMetrics,
    hctx: HitContext<'_>,
    policies: &[PolicySpec],
    hits: &[RuleHit],
) -> ApiResult<()> {
    if hits.is_empty() {
        return Ok(());
    }
    let stage = hctx.stage;
    let mut tx = db.begin().await?;
    record_hits_and_enforce_locks_in(&mut tx, hctx, policies, hits).await?;
    tx.commit().await?;
    record_hit_metrics(metrics, stage, hits);
    Ok(())
}

pub(crate) async fn record_hits_and_enforce_locks_in(
    tx: &mut sqlx::PgConnection,
    hctx: HitContext<'_>,
    policies: &[PolicySpec],
    hits: &[RuleHit],
) -> ApiResult<()> {
    let aggregated = aggregate_hits(hits);
    if aggregated.is_empty() {
        return Ok(());
    }
    let policy_map: HashMap<&str, &PolicySpec> = policies.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut touched_policies = HashSet::new();
    let mut ids = Vec::with_capacity(aggregated.len());
    let mut policy_ids = Vec::with_capacity(aggregated.len());
    let mut rule_kinds = Vec::with_capacity(aggregated.len());
    let mut actions = Vec::with_capacity(aggregated.len());
    let mut match_counts = Vec::with_capacity(aggregated.len());

    for hit in &aggregated {
        ids.push(Uuid::now_v7());
        policy_ids.push(hit.policy_id.as_str());
        rule_kinds.push(hit.rule_kind.as_str());
        actions.push(hit.action.as_str());
        match_counts.push(i32::try_from(hit.match_count).unwrap_or(i32::MAX).max(1));
        touched_policies.insert(hit.policy_id.as_str());
    }
    sqlx::query(
        "INSERT INTO guardrail_hits
            (id, policy_id, request_id, app_id, principal_id, api_key_id, stage, rule_kind, action, match_count)
         SELECT u.id, u.policy_id, $1, $2, $3, $4, $5, u.rule_kind, u.action, u.match_count
           FROM UNNEST($6::uuid[], $7::text[], $8::text[], $9::text[], $10::int4[])
                AS u(id, policy_id, rule_kind, action, match_count)",
    )
    .bind(hctx.request_id)
    .bind(hctx.app_id)
    .bind(hctx.principal_id)
    .bind(hctx.api_key_id)
    .bind(hctx.stage.as_str())
    .bind(&ids)
    .bind(&policy_ids)
    .bind(&rule_kinds)
    .bind(&actions)
    .bind(&match_counts)
    .execute(&mut *tx)
    .await?;

    let mut ordered_policies: Vec<&str> = touched_policies.into_iter().collect();
    ordered_policies.sort_unstable();

    for policy_id in ordered_policies {
        let Some(policy) = policy_map.get(policy_id).copied() else {
            continue;
        };
        let Some(limit) = &policy.hit_limit else {
            continue;
        };
        // Serialize concurrent threshold checks for the same (policy, app, principal) inside the tx.
        let lock_key = format!("guardrail_lock:{policy_id}:{}:{}", hctx.app_id, hctx.principal_id);
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&lock_key)
            .execute(&mut *tx)
            .await?;
        let hit_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)
               FROM guardrail_hits
              WHERE policy_id = $1 AND principal_id = $2 AND app_id = $3
                AND created_at >= now() - make_interval(mins => $4)",
        )
        .bind(policy_id)
        .bind(hctx.principal_id)
        .bind(hctx.app_id)
        .bind(limit.window_minutes)
        .fetch_one(&mut *tx)
        .await?;
        if hit_count < i64::from(limit.max_hits) {
            continue;
        }
        let already_locked: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM guardrail_locks
                 WHERE policy_id = $1 AND principal_id = $2 AND app_id = $3
                   AND cleared_at IS NULL AND locked_until > now()
             )",
        )
        .bind(policy_id)
        .bind(hctx.principal_id)
        .bind(hctx.app_id)
        .fetch_one(&mut *tx)
        .await?;
        if already_locked {
            continue;
        }
        let lock_id = Uuid::now_v7();
        let reason = limit
            .message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "Locked by guardrail policy '{}' after {} hits in {}m.",
                    policy.display_name, limit.max_hits, limit.window_minutes
                )
            });
        sqlx::query(
            "INSERT INTO guardrail_locks (id, policy_id, app_id, principal_id, reason, locked_until)
             VALUES ($1, $2, $3, $4, $5, now() + make_interval(mins => $6))",
        )
        .bind(lock_id)
        .bind(policy_id)
        .bind(hctx.app_id)
        .bind(hctx.principal_id)
        .bind(&reason)
        .bind(limit.lock_minutes)
        .execute(&mut *tx)
        .await?;
        let target_id = lock_id.to_string();
        audit::record(
            &mut *tx,
            Event::success(
                hctx.principal_id,
                hctx.request_id,
                "guardrail.lock",
                ("guardrail_lock", &target_id),
                serde_json::json!({
                    "policy_id": policy_id,
                    "app_id": hctx.app_id,
                    "hits": hit_count,
                    "lock_minutes": limit.lock_minutes,
                }),
            ),
        )
        .await?;
    }

    Ok(())
}

pub(crate) fn record_hit_metrics(metrics: &ProcessMetrics, stage: EvalStage, hits: &[RuleHit]) {
    for hit in aggregate_hits(hits) {
        metrics.record_guardrail_event(&hit.policy_id, stage.as_str(), hit.action.as_str());
    }
}
