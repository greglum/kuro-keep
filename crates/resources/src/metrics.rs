//! Operator usage breakdowns (`/api/v1/admin/usage/breakdown`) and Prometheus metrics
//! (`/api/v1/admin/metrics`). Exports aggregate metadata and token/cost totals only.

mod breakdown;

use std::{collections::BTreeMap, fmt::Write as _};

use axum::{
    extract::State as AxState,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use kernel::{ApiResult, context::Operator};

use crate::{accounting::period_of, state::State};

pub(crate) use breakdown::__path_breakdown;
pub use breakdown::{BreakdownQuery, breakdown};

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

fn write_header(out: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
}

fn write_scalar_gauge(out: &mut String, name: &str, help: &str, val: i64) {
    write_header(out, name, "gauge", help);
    let _ = writeln!(out, "{name} {val}");
}

fn write_req<'a>(
    out: &mut String,
    name: &str,
    kind: &str,
    help: &str,
    rows: impl Iterator<Item = (&'a str, &'a str, &'a str, &'a str, u64)>,
) {
    write_header(out, name, kind, help);
    for (app, res, op, oc, val) in rows {
        let _ = writeln!(
            out,
            "{name}{{app_id=\"{}\",resource_id=\"{}\",operation=\"{}\",outcome=\"{}\"}} {val}",
            escape_label(app),
            escape_label(res),
            escape_label(op),
            escape_label(oc),
        );
    }
}

fn write_tok<'a>(
    out: &mut String,
    name: &str,
    kind: &str,
    help: &str,
    rows: impl Iterator<Item = (&'a str, &'a str, &'a str, u64)>,
) {
    write_header(out, name, kind, help);
    for (app, res, dir, val) in rows {
        let _ = writeln!(
            out,
            "{name}{{app_id=\"{}\",resource_id=\"{}\",direction=\"{}\"}} {val}",
            escape_label(app),
            escape_label(res),
            escape_label(dir),
        );
    }
}

fn write_cost<'a>(
    out: &mut String,
    name: &str,
    kind: &str,
    help: &str,
    rows: impl Iterator<Item = (&'a str, &'a str, u64)>,
) {
    write_header(out, name, kind, help);
    for (app, res, val) in rows {
        let _ = writeln!(
            out,
            "{name}{{app_id=\"{}\",resource_id=\"{}\"}} {val}",
            escape_label(app),
            escape_label(res),
        );
    }
}

fn write_guard<'a>(
    out: &mut String,
    name: &str,
    kind: &str,
    help: &str,
    rows: impl Iterator<Item = (&'a str, &'a str, &'a str, u64)>,
) {
    write_header(out, name, kind, help);
    for (pol, st, act, val) in rows {
        let _ = writeln!(
            out,
            "{name}{{policy_id=\"{}\",stage=\"{}\",action=\"{}\"}} {val}",
            escape_label(pol),
            escape_label(st),
            escape_label(act),
        );
    }
}

/// `GET /api/v1/admin/metrics`: Prometheus text exposition metrics for operator scraping.
#[utoipa::path(get, path = "/api/v1/admin/metrics", tag = "usage", responses((status = 200, description = "Prometheus exposition metrics", content_type = "text/plain", body = String), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn prometheus(AxState(state): AxState<State>, _op: Operator) -> ApiResult<Response> {
    let db = &state.kernel.db;
    let snap = state.metrics.snapshot();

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

    let mut out = String::with_capacity(4096);
    write_req(
        &mut out,
        "kurokeep_requests_total",
        "counter",
        "Governed resource and gateway requests since process start.",
        snap.requests
            .iter()
            .map(|((a, r, o, oc), v)| (a.as_str(), r.as_str(), o.as_str(), oc.as_str(), *v)),
    );
    write_tok(
        &mut out,
        "kurokeep_tokens_total",
        "counter",
        "Accounted input and output tokens since process start.",
        snap.tokens
            .iter()
            .map(|((a, r, d), v)| (a.as_str(), r.as_str(), *d, *v)),
    );
    write_cost(
        &mut out,
        "kurokeep_cost_micros_total",
        "counter",
        "Accounted cost in USD microdollars since process start.",
        snap.cost_micros
            .iter()
            .map(|((a, r), v)| (a.as_str(), r.as_str(), *v)),
    );
    write_guard(
        &mut out,
        "kurokeep_guardrail_events_total",
        "counter",
        "Guardrail policy matches recorded since process start.",
        snap.guardrail_events
            .iter()
            .map(|((p, s, a), v)| (p.as_str(), s.as_str(), a.as_str(), *v)),
    );

    let mut durations: BTreeMap<(String, String, String), (i64, i64)> = BTreeMap::new();
    for r in &reqs {
        if r.duration_ms_count > 0 {
            let e = durations
                .entry((r.app_id.clone(), r.resource_id.clone(), r.operation.clone()))
                .or_insert((0, 0));
            e.0 = e.0.saturating_add(r.duration_ms_sum);
            e.1 = e.1.saturating_add(r.duration_ms_count);
        }
    }
    let u64_pos = |n: i64| u64::try_from(n).unwrap_or(0);
    write_req(
        &mut out,
        "kurokeep_retained_requests",
        "gauge",
        "Governed resource and gateway requests within the retention window.",
        reqs.iter().map(|r| {
            (
                r.app_id.as_str(),
                r.resource_id.as_str(),
                r.operation.as_str(),
                r.outcome.as_str(),
                u64_pos(r.cnt),
            )
        }),
    );
    write_tok(
        &mut out,
        "kurokeep_retained_tokens",
        "gauge",
        "Accounted input and output tokens within the retention window.",
        paid.iter().flat_map(|p| {
            let (a, r) = (p.app_id.as_str(), p.resource_id.as_str());
            [
                (a, r, "input", u64_pos(p.input_tokens)),
                (a, r, "output", u64_pos(p.output_tokens)),
            ]
        }),
    );
    write_cost(
        &mut out,
        "kurokeep_retained_cost_micros",
        "gauge",
        "Accounted cost in USD microdollars within the retention window.",
        paid.iter()
            .map(|p| (p.app_id.as_str(), p.resource_id.as_str(), u64_pos(p.cost_micros))),
    );
    write_guard(
        &mut out,
        "kurokeep_retained_guardrail_events",
        "gauge",
        "Guardrail policy matches recorded within the retention window.",
        hits.iter().map(|h| {
            (
                h.policy_id.as_str(),
                h.stage.as_str(),
                h.action.as_str(),
                u64_pos(h.cnt),
            )
        }),
    );

    write_scalar_gauge(
        &mut out,
        "kurokeep_active_api_keys",
        "Non-revoked unexpired virtual API keys.",
        active_keys,
    );
    write_scalar_gauge(
        &mut out,
        "kurokeep_enabled_routes",
        "Enabled model routing aliases.",
        enabled_routes,
    );
    write_scalar_gauge(
        &mut out,
        "kurokeep_enabled_prompts",
        "Enabled prompt registry entries.",
        enabled_prompts,
    );
    write_scalar_gauge(
        &mut out,
        "kurokeep_stored_threads",
        "Active stored conversation threads across opt-in apps.",
        stored_threads,
    );

    for (name, help, is_sum) in [
        (
            "kurokeep_request_duration_ms_sum",
            "Total finished request duration in milliseconds within the retention window.",
            true,
        ),
        (
            "kurokeep_request_duration_ms_count",
            "Finished requests with recorded duration within the retention window.",
            false,
        ),
    ] {
        write_header(&mut out, name, "gauge", help);
        for ((app_id, resource_id, operation), (sum, count)) in &durations {
            let val = if is_sum { sum } else { count };
            let _ = writeln!(
                out,
                "{name}{{app_id=\"{}\",resource_id=\"{}\",operation=\"{}\"}} {val}",
                escape_label(app_id),
                escape_label(resource_id),
                escape_label(operation),
            );
        }
    }

    write_header(
        &mut out,
        "kurokeep_budget_utilization_ratio",
        "gauge",
        "Current UTC month utilization ratio (settled plus open/unresolved holds divided by app allowance).",
    );
    for b in budgets {
        let app = escape_label(&b.app_id);
        if b.token_limit > 0 {
            let ratio = b.used_tokens as f64 / b.token_limit as f64;
            let _ = writeln!(
                out,
                "kurokeep_budget_utilization_ratio{{app_id=\"{app}\",metric=\"tokens\"}} {ratio:.6}"
            );
        }
        if let Some(cost_limit) = b.cost_limit_micros
            && cost_limit > 0
        {
            let ratio = b.used_cost_micros as f64 / cost_limit as f64;
            let _ = writeln!(
                out,
                "kurokeep_budget_utilization_ratio{{app_id=\"{app}\",metric=\"cost\"}} {ratio:.6}"
            );
        }
    }

    state.telemetry.write_prometheus(&mut out);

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
