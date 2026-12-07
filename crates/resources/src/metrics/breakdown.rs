use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Params,
    context::Operator,
    id::{ID_RULE, is_valid_id},
};
use serde::Deserialize;
use serde_json::Value;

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

    let breakdown: Value = sqlx::query_scalar(
        "WITH anchor AS (
             SELECT now() - ($1::bigint * interval '1 day') AS since
         ),
         window_rows AS MATERIALIZED (
             SELECT r.id, r.api_key_id, r.resource_id, r.operation, r.outcome, r.started_at, r.duration_ms,
                    COALESCE(p.input_tokens, 0) + COALESCE(p.output_tokens, 0) AS settled_tokens,
                    p.cost_micros
               FROM resource_requests r
               CROSS JOIN anchor a
               LEFT JOIN paid_operations p ON p.request_id = r.id
              WHERE r.started_at >= a.since
                AND ($2::text IS NULL OR r.app_id = $2)
         ),
         by_model_rows AS (
             SELECT resource_id, operation, COUNT(*) AS request_count,
                    jsonb_build_object(
                        'resource_id', resource_id,
                        'operation', operation,
                        'requests', COUNT(*),
                        'ok_requests', COUNT(*) FILTER (WHERE outcome = 'ok'),
                        'errors', COUNT(*) FILTER (WHERE outcome NOT IN ('ok', 'started', 'duplicate')),
                        'settled_tokens', COALESCE(SUM(settled_tokens), 0)::bigint,
                        'cost_micros', COALESCE(SUM(cost_micros), 0)::bigint,
                        'p50_ms', ROUND(percentile_cont(0.5) WITHIN GROUP (ORDER BY duration_ms) FILTER (WHERE duration_ms IS NOT NULL))::bigint,
                        'p95_ms', ROUND(percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms) FILTER (WHERE duration_ms IS NOT NULL))::bigint
                    ) AS item
               FROM window_rows
              GROUP BY resource_id, operation
              ORDER BY request_count DESC, resource_id ASC, operation ASC
              LIMIT 100
         ),
         by_key_rows AS (
             SELECT k.id, k.created_at, COUNT(r.id) AS request_count,
                    jsonb_build_object(
                        'key_id', k.id,
                        'name', k.name,
                        'key_prefix', k.key_prefix,
                        'app_id', k.app_id,
                        'requests', COUNT(r.id),
                        'errors', COUNT(r.id) FILTER (WHERE r.outcome NOT IN ('ok', 'started', 'duplicate')),
                        'settled_tokens', COALESCE(SUM(r.settled_tokens), 0)::bigint,
                        'cost_micros', COALESCE(SUM(r.cost_micros), 0)::bigint,
                        'p50_ms', ROUND(percentile_cont(0.5) WITHIN GROUP (ORDER BY r.duration_ms) FILTER (WHERE r.duration_ms IS NOT NULL))::bigint,
                        'p95_ms', ROUND(percentile_cont(0.95) WITHIN GROUP (ORDER BY r.duration_ms) FILTER (WHERE r.duration_ms IS NOT NULL))::bigint
                    ) AS item
               FROM api_keys k
               LEFT JOIN window_rows r ON r.api_key_id = k.id
              WHERE ($2::text IS NULL OR k.app_id = $2)
              GROUP BY k.id
              ORDER BY request_count DESC, k.created_at DESC, k.id DESC
              LIMIT 100
         ),
         by_day_rows AS (
             SELECT date_trunc('day', started_at AT TIME ZONE 'UTC') AS day,
                    jsonb_build_object(
                        'day', to_char(date_trunc('day', started_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD'),
                        'requests', COUNT(*),
                        'errors', COUNT(*) FILTER (WHERE outcome NOT IN ('ok', 'started', 'duplicate')),
                        'settled_tokens', COALESCE(SUM(settled_tokens), 0)::bigint,
                        'cost_micros', COALESCE(SUM(cost_micros), 0)::bigint
                    ) AS item
               FROM window_rows
              GROUP BY day
              ORDER BY day DESC
              LIMIT 92
         ),
         summary_row AS (
             SELECT jsonb_build_object(
                        'requests', COUNT(*),
                        'ok_requests', COUNT(*) FILTER (WHERE outcome = 'ok'),
                        'errors', COUNT(*) FILTER (WHERE outcome NOT IN ('ok', 'started', 'duplicate')),
                        'settled_tokens', COALESCE(SUM(settled_tokens), 0)::bigint,
                        'cost_micros', COALESCE(SUM(cost_micros), 0)::bigint,
                        'p50_ms', ROUND(percentile_cont(0.5) WITHIN GROUP (ORDER BY duration_ms) FILTER (WHERE duration_ms IS NOT NULL))::bigint,
                        'p95_ms', ROUND(percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms) FILTER (WHERE duration_ms IS NOT NULL))::bigint
                    ) AS item
               FROM window_rows
         ),
         guardrail_rows AS (
             SELECT g.policy_id, g.stage, g.action, COUNT(*) AS events,
                    jsonb_build_object(
                        'policy_id', g.policy_id,
                        'stage', g.stage,
                        'action', g.action,
                        'events', COUNT(*),
                        'matches', COALESCE(SUM(g.match_count), 0)::bigint
                    ) AS item
               FROM guardrail_hits g
               CROSS JOIN anchor a
              WHERE g.created_at >= a.since
                AND ($2::text IS NULL OR g.app_id = $2)
              GROUP BY g.policy_id, g.stage, g.action
              ORDER BY events DESC, g.policy_id ASC, g.stage ASC, g.action ASC
              LIMIT 100
         )
         SELECT jsonb_build_object(
             'window_days', $1::bigint,
             'summary', (SELECT item FROM summary_row),
             'by_model', COALESCE((SELECT jsonb_agg(item ORDER BY request_count DESC, resource_id ASC, operation ASC) FROM by_model_rows), '[]'::jsonb),
             'by_key', COALESCE((SELECT jsonb_agg(item ORDER BY request_count DESC, created_at DESC, id DESC) FROM by_key_rows), '[]'::jsonb),
             'by_day', COALESCE((SELECT jsonb_agg(item ORDER BY day DESC) FROM by_day_rows), '[]'::jsonb),
             'guardrail_hits', COALESCE((SELECT jsonb_agg(item ORDER BY events DESC, policy_id ASC, stage ASC, action ASC) FROM guardrail_rows), '[]'::jsonb)
         )",
    )
    .bind(days)
    .bind(app_id)
    .fetch_one(db)
    .await?;

    Ok(Json(breakdown))
}
