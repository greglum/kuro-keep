use axum::{Json, extract::State as AxState};
use kernel::{ApiResult, context::Operator};
use serde::{Deserialize, Serialize};
use sqlx::types::Json as DbJson;
use utoipa::ToSchema;

use crate::{
    accounting::{held_cost, held_states, period_of},
    state::State,
};

#[derive(Deserialize, Serialize, ToSchema)]
pub struct AdminOverviewResponse {
    unresolved: UnresolvedOverview,
    guardrails: GuardrailOverview,
    gateway: GatewayOverview,
    apps: AppOverview,
    traffic_30d: TrafficOverview,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct UnresolvedOverview {
    count: i64,
    held_cost_micros: i64,
    held_tokens: i64,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct GuardrailOverview {
    enabled_policies: i64,
    total_policies: i64,
    active_locks: i64,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct GatewayOverview {
    active_keys: i64,
    total_keys: i64,
    enabled_routes: i64,
    total_routes: i64,
    enabled_prompts: i64,
    total_prompts: i64,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct AppOverview {
    total: i64,
    enabled: i64,
    with_active_release: i64,
    budget_warning_count: i64,
    budget_warnings: Vec<BudgetWarning>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct BudgetWarning {
    app_id: String,
    display_name: String,
    cost_ratio: f64,
    token_ratio: f64,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct TrafficOverview {
    requests: i64,
    errors: i64,
    settled_tokens: i64,
    cost_micros: i64,
    guardrail_hits: i64,
}

#[utoipa::path(
    get, path = "/api/v1/admin/overview", tag = "usage",
    responses(
        (status = 200, description = "Operator overview", body = AdminOverviewResponse),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody),
    )
)]
pub async fn get(AxState(state): AxState<State>, _op: Operator) -> ApiResult<Json<AdminOverviewResponse>> {
    let DbJson(summary) = sqlx::query_scalar(concat!(
        "WITH holds AS (
             SELECT app_id, SUM(est_tokens) AS tokens, ", held_cost!(), " AS cost,
                    COUNT(*) FILTER (WHERE state = 'unresolved') AS unresolved_count,
                    SUM(est_tokens) FILTER (WHERE state = 'unresolved') AS unresolved_tokens,
                    SUM(est_cost_micros) FILTER (WHERE state = 'unresolved') AS unresolved_cost
               FROM paid_operations WHERE ", held_states!(), "
              GROUP BY app_id
         ),
         budget_usage AS (
             SELECT a.id AS app_id, a.display_name, b.token_limit, b.cost_limit_micros,
                    COALESCE(t.settled_tokens, 0) + COALESCE(h.tokens, 0) AS tokens,
                    COALESCE(t.settled_cost_micros, 0) + COALESCE(h.cost, 0) AS cost
               FROM app_budgets b
               JOIN apps a ON a.id = b.app_id
               LEFT JOIN paid_app_period_totals t ON t.app_id = b.app_id AND t.period = $1
               LEFT JOIN holds h ON h.app_id = b.app_id
         ),
         ratios AS (
             SELECT app_id, display_name,
                    CASE WHEN cost_limit_micros > 0 THEN cost / cost_limit_micros
                         WHEN cost_limit_micros = 0 AND cost > 0 THEN 1 ELSE 0 END AS cost_ratio,
                    CASE WHEN token_limit > 0 THEN tokens / token_limit
                         WHEN tokens > 0 THEN 1 ELSE 0 END AS token_ratio
               FROM budget_usage
         ),
         warnings AS (
             SELECT * FROM ratios WHERE GREATEST(cost_ratio, token_ratio) >= 0.8
         ),
         window_start AS (SELECT now() - interval '30 days' AS since),
         traffic AS (
             SELECT COUNT(*) AS requests,
                    COUNT(*) FILTER (WHERE r.outcome NOT IN ('ok', 'started', 'duplicate')) AS errors,
                    COALESCE(SUM(COALESCE(p.input_tokens, 0) + COALESCE(p.output_tokens, 0)), 0) AS settled_tokens,
                    COALESCE(SUM(p.cost_micros), 0) AS cost_micros
               FROM resource_requests r
               LEFT JOIN paid_operations p ON p.request_id = r.id AND p.state = 'settled'
              WHERE r.started_at >= (SELECT since FROM window_start)
         ),
         keys AS (
             SELECT COUNT(*) AS total_keys,
                    COUNT(*) FILTER (WHERE revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())) AS active_keys
               FROM api_keys
         ),
         routes AS (
             SELECT COUNT(*) AS total_routes, COUNT(*) FILTER (WHERE enabled) AS enabled_routes FROM model_routes
         ),
         prompt_counts AS (
             SELECT COUNT(*) AS total_prompts, COUNT(*) FILTER (WHERE enabled) AS enabled_prompts FROM prompts
         )
         SELECT jsonb_build_object(
             'unresolved', (SELECT jsonb_build_object(
                 'count', COALESCE(SUM(unresolved_count), 0),
                 'held_cost_micros', COALESCE(SUM(unresolved_cost), 0),
                 'held_tokens', COALESCE(SUM(unresolved_tokens), 0)
             ) FROM holds),
             'guardrails', (SELECT jsonb_build_object(
                 'enabled_policies', COUNT(*) FILTER (WHERE enabled), 'total_policies', COUNT(*),
                 'active_locks', (SELECT COUNT(*) FROM guardrail_locks
                                   WHERE cleared_at IS NULL AND locked_until > now())
             ) FROM guardrail_policies),
             'gateway', (SELECT to_jsonb(keys) || to_jsonb(routes) || to_jsonb(prompt_counts)
                           FROM keys, routes, prompt_counts),
             'apps', (SELECT jsonb_build_object(
                 'total', COUNT(*), 'enabled', COUNT(*) FILTER (WHERE enabled),
                 'with_active_release', COUNT(*) FILTER (WHERE active_release IS NOT NULL),
                 'budget_warning_count', (SELECT COUNT(*) FROM warnings),
                 'budget_warnings', COALESCE((
                     SELECT jsonb_agg(to_jsonb(w) ORDER BY GREATEST(w.cost_ratio, w.token_ratio) DESC, w.app_id)
                       FROM (SELECT * FROM warnings
                              ORDER BY GREATEST(cost_ratio, token_ratio) DESC, app_id LIMIT 50) w
                 ), '[]'::jsonb)
             ) FROM apps),
             'traffic_30d', (SELECT to_jsonb(traffic) || jsonb_build_object(
                 'guardrail_hits', (SELECT COUNT(*) FROM guardrail_hits WHERE created_at >= (SELECT since FROM window_start))
             ) FROM traffic)
         )",
    ))
    .bind(period_of(time::OffsetDateTime::now_utc()))
    .fetch_one(&state.kernel.db)
    .await?;
    Ok(Json(summary))
}
