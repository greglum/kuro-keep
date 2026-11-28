//! Operator usage breakdowns (`/api/v1/admin/usage/breakdown`) and Prometheus metrics
//! (`/api/v1/admin/metrics`). Exports aggregate metadata and token/cost totals only.

use std::{collections::BTreeMap, fmt::Write as _};

use axum::{
    Json,
    extract::State as AxState,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use kernel::{ApiResult, Params, context::Operator, id::invalid_id, id::is_valid_id};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{accounting::period_of, state::State};

#[derive(Deserialize)]
pub struct BreakdownQuery {
    days: Option<i64>,
    app_id: Option<String>,
}

/// `GET /api/v1/admin/usage/breakdown`: aggregate usage by model, virtual API key, and guardrail policy.
#[utoipa::path(get, path = "/api/v1/admin/usage/breakdown", tag = "usage", responses((status = 200, description = "Usage breakdown by model, key, and guardrail policy", body = serde_json::Value), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn breakdown(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<BreakdownQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(app_id) = q.app_id.as_deref()
        && !is_valid_id(app_id)
    {
        return Err(invalid_id().field("app_id"));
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
                'errors', COUNT(*) FILTER (WHERE r.outcome NOT IN ('ok', 'started')),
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
                'errors', COUNT(r.id) FILTER (WHERE r.outcome NOT IN ('ok', 'started')),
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
                'errors', COUNT(*) FILTER (WHERE r.outcome NOT IN ('ok', 'started')),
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
                'errors', COUNT(*) FILTER (WHERE r.outcome NOT IN ('ok', 'started')),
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

#[derive(sqlx::FromRow)]
struct ReqMetricRow {
    app_id: String,
    resource_id: String,
    operation: String,
    outcome: String,
    cnt: i64,
    duration_ms_sum: i64,
    duration_ms_count: i64,
}

#[derive(sqlx::FromRow)]
struct PaidMetricRow {
    app_id: String,
    resource_id: String,
    input_tokens: i64,
    output_tokens: i64,
    cost_micros: i64,
}

#[derive(sqlx::FromRow)]
struct GuardrailMetricRow {
    policy_id: String,
    stage: String,
    action: String,
    cnt: i64,
}

#[derive(sqlx::FromRow)]
struct BudgetUtilRow {
    app_id: String,
    token_limit: i64,
    cost_limit_micros: Option<i64>,
    used_tokens: i64,
    used_cost_micros: i64,
}

pub(crate) fn escape_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

/// `GET /api/v1/admin/metrics`: Prometheus text exposition metrics for operator scraping.
#[utoipa::path(get, path = "/api/v1/admin/metrics", tag = "usage", responses((status = 200, description = "Prometheus exposition metrics", content_type = "text/plain", body = String), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn prometheus(AxState(state): AxState<State>, _op: Operator) -> ApiResult<Response> {
    let db = &state.kernel.db;

    let reqs: Vec<ReqMetricRow> = sqlx::query_as(
        "SELECT app_id, resource_id, operation, outcome,
                COUNT(*)::bigint AS cnt,
                COALESCE(SUM(duration_ms), 0)::bigint AS duration_ms_sum,
                COUNT(duration_ms)::bigint AS duration_ms_count
           FROM resource_requests
          GROUP BY app_id, resource_id, operation, outcome
          ORDER BY app_id, resource_id, operation, outcome",
    )
    .fetch_all(db)
    .await?;

    let paid: Vec<PaidMetricRow> = sqlx::query_as(
        "SELECT app_id, resource_id,
                COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                COALESCE(SUM(cost_micros), 0)::bigint AS cost_micros
           FROM paid_operations
          GROUP BY app_id, resource_id
          ORDER BY app_id, resource_id",
    )
    .fetch_all(db)
    .await?;

    let hits: Vec<GuardrailMetricRow> = sqlx::query_as(
        "SELECT policy_id, stage, action, COUNT(*)::bigint AS cnt
           FROM guardrail_hits
          GROUP BY policy_id, stage, action
          ORDER BY policy_id, stage, action",
    )
    .fetch_all(db)
    .await?;

    let active_keys: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM api_keys WHERE revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())",
    )
    .fetch_one(db)
    .await?;
    let enabled_routes: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM model_routes WHERE enabled")
        .fetch_one(db)
        .await?;
    let enabled_prompts: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM prompts WHERE enabled")
        .fetch_one(db)
        .await?;
    let stored_threads: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM threads")
        .fetch_one(db)
        .await?;
    let period = period_of(time::OffsetDateTime::now_utc());
    let budgets: Vec<BudgetUtilRow> = sqlx::query_as(
        "SELECT b.app_id,
                b.token_limit,
                b.cost_limit_micros,
                (COALESCE(t.settled_tokens, 0) + COALESCE(h.tokens, 0))::bigint AS used_tokens,
                (COALESCE(t.settled_cost_micros, 0) + COALESCE(h.cost, 0))::bigint AS used_cost_micros
           FROM app_budgets b
           LEFT JOIN paid_app_period_totals t ON t.app_id = b.app_id AND t.period = $1
           LEFT JOIN (
                SELECT app_id,
                       COALESCE(SUM(est_tokens), 0) AS tokens,
                       COALESCE(SUM(COALESCE(est_cost_micros, 0)), 0) AS cost
                  FROM paid_operations
                 WHERE state IN ('reserved', 'dispatched', 'unresolved')
                 GROUP BY app_id
           ) h ON h.app_id = b.app_id
          ORDER BY b.app_id",
    )
    .bind(period)
    .fetch_all(db)
    .await?;

    let mut out = String::with_capacity(2048);
    let _ = writeln!(
        out,
        "# HELP kurogate_requests_total Governed resource and gateway requests."
    );
    let _ = writeln!(out, "# TYPE kurogate_requests_total counter");
    let mut durations: BTreeMap<(String, String, String), (i64, i64)> = BTreeMap::new();
    for r in reqs {
        let _ = writeln!(
            out,
            "kurogate_requests_total{{app_id=\"{}\",resource_id=\"{}\",operation=\"{}\",outcome=\"{}\"}} {}",
            escape_label(&r.app_id),
            escape_label(&r.resource_id),
            escape_label(&r.operation),
            escape_label(&r.outcome),
            r.cnt
        );
        if r.duration_ms_count > 0 {
            let entry = durations
                .entry((r.app_id, r.resource_id, r.operation))
                .or_insert((0, 0));
            entry.0 = entry.0.saturating_add(r.duration_ms_sum);
            entry.1 = entry.1.saturating_add(r.duration_ms_count);
        }
    }

    let _ = writeln!(
        out,
        "# HELP kurogate_tokens_total Accounted input and output tokens."
    );
    let _ = writeln!(out, "# TYPE kurogate_tokens_total counter");
    for p in &paid {
        let app = escape_label(&p.app_id);
        let res = escape_label(&p.resource_id);
        let _ = writeln!(
            out,
            "kurogate_tokens_total{{app_id=\"{app}\",resource_id=\"{res}\",direction=\"input\"}} {}",
            p.input_tokens
        );
        let _ = writeln!(
            out,
            "kurogate_tokens_total{{app_id=\"{app}\",resource_id=\"{res}\",direction=\"output\"}} {}",
            p.output_tokens
        );
    }

    let _ = writeln!(
        out,
        "# HELP kurogate_cost_micros_total Accounted cost in USD microdollars."
    );
    let _ = writeln!(out, "# TYPE kurogate_cost_micros_total counter");
    for p in &paid {
        let _ = writeln!(
            out,
            "kurogate_cost_micros_total{{app_id=\"{}\",resource_id=\"{}\"}} {}",
            escape_label(&p.app_id),
            escape_label(&p.resource_id),
            p.cost_micros
        );
    }

    let _ = writeln!(
        out,
        "# HELP kurogate_guardrail_events_total Guardrail policy matches recorded."
    );
    let _ = writeln!(out, "# TYPE kurogate_guardrail_events_total counter");
    for h in hits {
        let _ = writeln!(
            out,
            "kurogate_guardrail_events_total{{policy_id=\"{}\",stage=\"{}\",action=\"{}\"}} {}",
            escape_label(&h.policy_id),
            escape_label(&h.stage),
            escape_label(&h.action),
            h.cnt
        );
    }

    let _ = writeln!(
        out,
        "# HELP kurogate_active_api_keys Non-revoked unexpired virtual API keys."
    );
    let _ = writeln!(out, "# TYPE kurogate_active_api_keys gauge");
    let _ = writeln!(out, "kurogate_active_api_keys {active_keys}");

    let _ = writeln!(
        out,
        "# HELP kurogate_enabled_routes Enabled model routing aliases."
    );
    let _ = writeln!(out, "# TYPE kurogate_enabled_routes gauge");
    let _ = writeln!(out, "kurogate_enabled_routes {enabled_routes}");

    let _ = writeln!(
        out,
        "# HELP kurogate_enabled_prompts Enabled prompt registry entries."
    );
    let _ = writeln!(out, "# TYPE kurogate_enabled_prompts gauge");
    let _ = writeln!(out, "kurogate_enabled_prompts {enabled_prompts}");

    let _ = writeln!(
        out,
        "# HELP kurogate_stored_threads Active stored conversation threads across opt-in apps."
    );
    let _ = writeln!(out, "# TYPE kurogate_stored_threads gauge");
    let _ = writeln!(out, "kurogate_stored_threads {stored_threads}");

    let _ = writeln!(
        out,
        "# HELP kurogate_request_duration_ms_sum Total finished request duration in milliseconds within the retention window."
    );
    let _ = writeln!(out, "# TYPE kurogate_request_duration_ms_sum gauge");
    for ((app_id, resource_id, operation), (sum, _)) in &durations {
        let _ = writeln!(
            out,
            "kurogate_request_duration_ms_sum{{app_id=\"{}\",resource_id=\"{}\",operation=\"{}\"}} {}",
            escape_label(app_id),
            escape_label(resource_id),
            escape_label(operation),
            sum
        );
    }

    let _ = writeln!(
        out,
        "# HELP kurogate_request_duration_ms_count Finished requests with recorded duration within the retention window."
    );
    let _ = writeln!(out, "# TYPE kurogate_request_duration_ms_count gauge");
    for ((app_id, resource_id, operation), (_, count)) in &durations {
        let _ = writeln!(
            out,
            "kurogate_request_duration_ms_count{{app_id=\"{}\",resource_id=\"{}\",operation=\"{}\"}} {}",
            escape_label(app_id),
            escape_label(resource_id),
            escape_label(operation),
            count
        );
    }

    let _ = writeln!(
        out,
        "# HELP kurogate_budget_utilization_ratio Current UTC month utilization ratio (settled plus open/unresolved holds divided by app allowance)."
    );
    let _ = writeln!(out, "# TYPE kurogate_budget_utilization_ratio gauge");
    for b in budgets {
        let app = escape_label(&b.app_id);
        if b.token_limit > 0 {
            let ratio = b.used_tokens as f64 / b.token_limit as f64;
            let _ = writeln!(
                out,
                "kurogate_budget_utilization_ratio{{app_id=\"{app}\",metric=\"tokens\"}} {ratio:.6}"
            );
        }
        if let Some(cost_limit) = b.cost_limit_micros
            && cost_limit > 0
        {
            let ratio = b.used_cost_micros as f64 / cost_limit as f64;
            let _ = writeln!(
                out,
                "kurogate_budget_utilization_ratio{{app_id=\"{app}\",metric=\"cost\"}} {ratio:.6}"
            );
        }
    }

    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        out,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::escape_label;

    #[test]
    fn escapes_prometheus_label_special_chars() {
        assert_eq!(escape_label("a\\b\"c\nd\re"), "a\\\\b\\\"c\\nd e");
    }
}
