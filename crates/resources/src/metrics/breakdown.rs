use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Params,
    context::Operator,
    id::{ID_RULE, is_valid_id},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::state::State;

#[derive(Deserialize)]
pub struct BreakdownQuery {
    days: Option<i64>,
    app_id: Option<String>,
}

/// `GET /api/v1/admin/usage/breakdown`: aggregate usage by model, virtual API key, and guardrail policy.
/// A `duplicate` row is an idempotent replay answered 200, so `errors` leaves it out.
#[utoipa::path(get, path = "/api/v1/admin/usage/breakdown", tag = "usage", responses((status = 200, description = "Usage breakdown by model, key, and guardrail policy", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn breakdown(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<super::BreakdownQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(app_id) = q.app_id.as_deref()
        && !is_valid_id(app_id)
    {
        return Err(ApiError::validation(format!("app_id query parameter: {ID_RULE}")));
    }
    let days = q.days.unwrap_or(30).clamp(1, 90);
    let app_id = q.app_id.as_deref();
    let db = &state.kernel.db;

    let by_model: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'resource_id', r.resource_id,
                'operation', r.operation,
                'requests', COUNT(*),
                'ok_requests', COUNT(*) FILTER (WHERE r.outcome = 'ok'),
                'errors', COUNT(*) FILTER (WHERE r.outcome NOT IN ('ok', 'started', 'duplicate')),
                'settled_tokens', COALESCE(SUM(COALESCE(p.input_tokens, 0) + COALESCE(p.output_tokens, 0)), 0)::bigint,
                'cost_micros', COALESCE(SUM(p.cost_micros), 0)::bigint,
                'p50_ms', ROUND(percentile_cont(0.5) WITHIN GROUP (ORDER BY r.duration_ms) FILTER (WHERE r.duration_ms IS NOT NULL))::bigint,
                'p95_ms', ROUND(percentile_cont(0.95) WITHIN GROUP (ORDER BY r.duration_ms) FILTER (WHERE r.duration_ms IS NOT NULL))::bigint
            )
           FROM resource_requests r
           LEFT JOIN paid_operations p ON p.request_id = r.id
          WHERE r.started_at >= now() - ($1::bigint * interval '1 day')
            AND ($2::text IS NULL OR r.app_id = $2)
          GROUP BY r.resource_id, r.operation
          ORDER BY COUNT(*) DESC, r.resource_id ASC
          LIMIT 100",
    )
    .bind(days)
    .bind(app_id)
    .fetch_all(db)
    .await?;

    let by_key: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'key_id', k.id,
                'name', k.name,
                'key_prefix', k.key_prefix,
                'app_id', k.app_id,
                'requests', COUNT(r.id),
                'errors', COUNT(r.id) FILTER (WHERE r.outcome NOT IN ('ok', 'started', 'duplicate')),
                'settled_tokens', COALESCE(SUM(COALESCE(p.input_tokens, 0) + COALESCE(p.output_tokens, 0)), 0)::bigint,
                'cost_micros', COALESCE(SUM(p.cost_micros), 0)::bigint,
                'p50_ms', ROUND(percentile_cont(0.5) WITHIN GROUP (ORDER BY r.duration_ms) FILTER (WHERE r.duration_ms IS NOT NULL))::bigint,
                'p95_ms', ROUND(percentile_cont(0.95) WITHIN GROUP (ORDER BY r.duration_ms) FILTER (WHERE r.duration_ms IS NOT NULL))::bigint
            )
           FROM api_keys k
           LEFT JOIN resource_requests r ON r.api_key_id = k.id
            AND r.started_at >= now() - ($1::bigint * interval '1 day')
           LEFT JOIN paid_operations p ON p.request_id = r.id
          WHERE ($2::text IS NULL OR k.app_id = $2)
          GROUP BY k.id, k.name, k.key_prefix, k.app_id
          ORDER BY COUNT(r.id) DESC, k.created_at DESC
          LIMIT 100",
    )
    .bind(days)
    .bind(app_id)
    .fetch_all(db)
    .await?;

    let by_day: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'day', to_char(date_trunc('day', r.started_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD'),
                'requests', COUNT(*),
                'errors', COUNT(*) FILTER (WHERE r.outcome NOT IN ('ok', 'started', 'duplicate')),
                'settled_tokens', COALESCE(SUM(COALESCE(p.input_tokens, 0) + COALESCE(p.output_tokens, 0)), 0)::bigint,
                'cost_micros', COALESCE(SUM(p.cost_micros), 0)::bigint
            )
           FROM resource_requests r
           LEFT JOIN paid_operations p ON p.request_id = r.id
          WHERE r.started_at >= now() - ($1::bigint * interval '1 day')
            AND ($2::text IS NULL OR r.app_id = $2)
          GROUP BY date_trunc('day', r.started_at AT TIME ZONE 'UTC')
          ORDER BY date_trunc('day', r.started_at AT TIME ZONE 'UTC') DESC
          LIMIT 92",
    )
    .bind(days)
    .bind(app_id)
    .fetch_all(db)
    .await?;

    let summary: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'requests', COUNT(*),
                'ok_requests', COUNT(*) FILTER (WHERE r.outcome = 'ok'),
                'errors', COUNT(*) FILTER (WHERE r.outcome NOT IN ('ok', 'started', 'duplicate')),
                'settled_tokens', COALESCE(SUM(COALESCE(p.input_tokens, 0) + COALESCE(p.output_tokens, 0)), 0)::bigint,
                'cost_micros', COALESCE(SUM(p.cost_micros), 0)::bigint,
                'p50_ms', ROUND(percentile_cont(0.5) WITHIN GROUP (ORDER BY r.duration_ms) FILTER (WHERE r.duration_ms IS NOT NULL))::bigint,
                'p95_ms', ROUND(percentile_cont(0.95) WITHIN GROUP (ORDER BY r.duration_ms) FILTER (WHERE r.duration_ms IS NOT NULL))::bigint
            )
           FROM resource_requests r
           LEFT JOIN paid_operations p ON p.request_id = r.id
          WHERE r.started_at >= now() - ($1::bigint * interval '1 day')
            AND ($2::text IS NULL OR r.app_id = $2)",
    )
    .bind(days)
    .bind(app_id)
    .fetch_one(db)
    .await?;

    let guardrail_hits: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                'policy_id', policy_id,
                'stage', stage,
                'action', action,
                'events', COUNT(*),
                'matches', COALESCE(SUM(match_count), 0)::bigint
            )
           FROM guardrail_hits
          WHERE created_at >= now() - ($1::bigint * interval '1 day')
            AND ($2::text IS NULL OR app_id = $2)
          GROUP BY policy_id, stage, action
          ORDER BY COUNT(*) DESC, policy_id ASC
          LIMIT 100",
    )
    .bind(days)
    .bind(app_id)
    .fetch_all(db)
    .await?;

    Ok(Json(json!({
        "window_days": days,
        "summary": summary,
        "by_model": by_model,
        "by_key": by_key,
        "by_day": by_day,
        "guardrail_hits": guardrail_hits,
    })))
}
