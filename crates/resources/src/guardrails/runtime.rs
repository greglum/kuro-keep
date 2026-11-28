//! Database loading, hit recording, rolling lockouts, and runtime input/output evaluation.

use std::collections::{HashMap, HashSet};

use kernel::{
    ApiError, ApiResult, Code,
    audit::{self, Event},
};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use super::{
    engine::{
        EvalStage, GuardrailAction, GuardrailRule, GuardrailStage, HitLimit, MAX_EVAL_BYTES, PolicySpec,
        RuleHit, evaluate_text_bounded,
    },
    tool_json::{evaluate_immutable_text, evaluate_tool_arguments, evaluate_tool_definitions},
};
use crate::model::{Message, ToolDefinition};

#[derive(sqlx::FromRow)]
struct PolicyRow {
    id: String,
    display_name: String,
    stage: String,
    action: String,
    enabled: bool,
    rules: Json<Vec<GuardrailRule>>,
    hit_limit: Option<Json<HitLimit>>,
}

impl PolicyRow {
    fn into_spec(self) -> Option<PolicySpec> {
        Some(PolicySpec {
            id: self.id,
            display_name: self.display_name,
            stage: GuardrailStage::parse(&self.stage)?,
            action: GuardrailAction::parse(&self.action)?,
            enabled: self.enabled,
            rules: self.rules.0,
            hit_limit: self.hit_limit.map(|h| h.0),
        })
    }
}

pub(crate) struct HitContext<'a> {
    pub request_id: Uuid,
    pub app_id: &'a str,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
    pub stage: EvalStage,
}

pub(crate) async fn check_lock(db: &PgPool, principal_id: Uuid, app_id: &str) -> ApiResult<()> {
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT reason
           FROM guardrail_locks
          WHERE principal_id = $1 AND app_id = $2
            AND cleared_at IS NULL AND locked_until > now()
          ORDER BY locked_until DESC
          LIMIT 1",
    )
    .bind(principal_id)
    .bind(app_id)
    .fetch_optional(db)
    .await?;
    if let Some(reason) = reason {
        return Err(ApiError::with_message(Code::Forbidden, reason).field("guardrail_lock"));
    }
    Ok(())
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
    Ok(rows.into_iter().filter_map(PolicyRow::into_spec).collect())
}

pub(crate) async fn record_hits_and_enforce_locks(
    db: &PgPool,
    hctx: HitContext<'_>,
    policies: &[PolicySpec],
    hits: &[RuleHit],
) -> ApiResult<()> {
    if hits.is_empty() {
        return Ok(());
    }
    let policy_map: HashMap<&str, &PolicySpec> = policies.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut tx = db.begin().await?;
    let mut touched_policies = HashSet::new();

    for hit in hits {
        let count = i32::try_from(hit.match_count).unwrap_or(i32::MAX).max(1);
        sqlx::query(
            "INSERT INTO guardrail_hits
                (id, policy_id, request_id, app_id, principal_id, api_key_id, stage, rule_kind, action, match_count)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(Uuid::now_v7())
        .bind(&hit.policy_id)
        .bind(Some(hctx.request_id))
        .bind(hctx.app_id)
        .bind(hctx.principal_id)
        .bind(hctx.api_key_id)
        .bind(hctx.stage.as_str())
        .bind(&hit.rule_kind)
        .bind(hit.action.as_str())
        .bind(count)
        .execute(&mut *tx)
        .await?;
        touched_policies.insert(hit.policy_id.as_str());
    }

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

    tx.commit().await?;
    Ok(())
}

/// Check active lockouts and evaluate input policies on `system`, `messages`, and `tools` in place.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_input(
    db: &PgPool,
    request_id: Uuid,
    app_id: &str,
    principal_id: Uuid,
    api_key_id: Option<Uuid>,
    system: &mut Option<String>,
    messages: &mut [Message],
    tools: &mut [ToolDefinition],
) -> ApiResult<()> {
    check_lock(db, principal_id, app_id).await?;
    let policies = load_policies(db, Some(app_id), EvalStage::Input).await?;
    if policies.is_empty() {
        return Ok(());
    }

    let mut all_hits = Vec::new();
    let mut blocked_msg: Option<String> = None;
    let mut remaining = MAX_EVAL_BYTES;

    if let Some(sys) = system.as_mut() {
        let out = evaluate_text_bounded(&policies, EvalStage::Input, sys, remaining);
        remaining = remaining.saturating_sub(out.text.len());
        *sys = out.text;
        all_hits.extend(out.hits);
        if out.blocked {
            blocked_msg = out.block_message;
        }
    }

    if blocked_msg.is_none() && !tools.is_empty() {
        evaluate_tool_definitions(&policies, tools, &mut remaining, &mut all_hits, &mut blocked_msg);
    }

    if blocked_msg.is_none() {
        'msgs: for msg in messages.iter_mut() {
            let out = evaluate_text_bounded(&policies, EvalStage::Input, &msg.content, remaining);
            remaining = remaining.saturating_sub(out.text.len());
            msg.content = out.text;
            all_hits.extend(out.hits);
            if out.blocked {
                blocked_msg = out.block_message;
                break 'msgs;
            }
            for tc in &mut msg.tool_calls {
                evaluate_immutable_text(
                    &policies,
                    EvalStage::Input,
                    &tc.name,
                    &mut remaining,
                    &mut all_hits,
                    &mut blocked_msg,
                    "Tool call name violated a guardrail policy.",
                );
                if blocked_msg.is_some() {
                    break 'msgs;
                }
                tc.arguments = evaluate_tool_arguments(
                    &policies,
                    EvalStage::Input,
                    &tc.arguments,
                    &mut remaining,
                    &mut all_hits,
                    &mut blocked_msg,
                );
                if blocked_msg.is_some() {
                    break 'msgs;
                }
            }
        }
    }

    if !all_hits.is_empty() {
        record_hits_and_enforce_locks(
            db,
            HitContext {
                request_id,
                app_id,
                principal_id,
                api_key_id,
                stage: EvalStage::Input,
            },
            &policies,
            &all_hits,
        )
        .await?;
    }

    if let Some(reason) = blocked_msg {
        return Err(ApiError::with_message(Code::ValidationFailed, reason).field("guardrail"));
    }
    Ok(())
}

/// Evaluate pre-loaded output policies across response text and any tool-call arguments in one
/// shared `MAX_EVAL_BYTES` budget, recording hits and rolling lockouts once per response.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_output_parts_with_policies(
    db: &PgPool,
    request_id: Uuid,
    app_id: &str,
    principal_id: Uuid,
    api_key_id: Option<Uuid>,
    policies: &[PolicySpec],
    text: &str,
    tool_calls: &[crate::model::ToolCall],
) -> ApiResult<Result<(String, Vec<crate::model::ToolCall>), String>> {
    if policies.is_empty() {
        return Ok(Ok((text.to_owned(), tool_calls.to_vec())));
    }
    let mut remaining = MAX_EVAL_BYTES;
    let mut all_hits = Vec::new();
    let mut blocked_msg: Option<String> = None;

    let text_out = evaluate_text_bounded(policies, EvalStage::Output, text, remaining);
    remaining = remaining.saturating_sub(text_out.text.len());
    all_hits.extend(text_out.hits);
    if text_out.blocked {
        blocked_msg = text_out.block_message;
    }

    let mut safe_tools = Vec::with_capacity(tool_calls.len());
    if blocked_msg.is_none() {
        for tc in tool_calls {
            evaluate_immutable_text(
                policies,
                EvalStage::Output,
                &tc.name,
                &mut remaining,
                &mut all_hits,
                &mut blocked_msg,
                "Tool call name violated a guardrail policy.",
            );
            if blocked_msg.is_some() {
                break;
            }
            let safe_args = evaluate_tool_arguments(
                policies,
                EvalStage::Output,
                &tc.arguments,
                &mut remaining,
                &mut all_hits,
                &mut blocked_msg,
            );
            if blocked_msg.is_some() {
                break;
            }
            safe_tools.push(crate::model::ToolCall {
                id: tc.id.clone(),
                name: tc.name.clone(),
                arguments: safe_args,
                thought_signature: tc.thought_signature.clone(),
            });
        }
    }

    if !all_hits.is_empty() {
        record_hits_and_enforce_locks(
            db,
            HitContext {
                request_id,
                app_id,
                principal_id,
                api_key_id,
                stage: EvalStage::Output,
            },
            policies,
            &all_hits,
        )
        .await?;
    }

    if let Some(reason) = blocked_msg {
        Ok(Err(reason))
    } else {
        Ok(Ok((text_out.text, safe_tools)))
    }
}
