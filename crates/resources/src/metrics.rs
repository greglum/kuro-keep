//! Operator usage breakdowns (`/api/v1/admin/usage/breakdown`) and Prometheus metrics
//! (`/api/v1/admin/metrics`). Exports aggregate metadata and token/cost totals only.

mod breakdown;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::State as AxState,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use kernel::{ApiError, ApiResult, context::Operator};
use sqlx::PgPool;
use tokio::sync::watch;

use crate::{
    accounting::{held_cost, held_states, period_of},
    process_metrics::{MAX_SERIES, OTHER},
    state::State,
};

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

pub(crate) fn write_header(out: &mut String, name: &str, kind: &str, help: &str) {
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

async fn load_retained_metrics(
    db: &PgPool,
    max_series: i64,
) -> Result<(Vec<ReqMetricRow>, Vec<PaidMetricRow>, Vec<GuardrailMetricRow>), sqlx::Error> {
    let reqs = sqlx::query_as(
        "WITH ranked AS (
             SELECT app_id, resource_id, operation, outcome,
                    COUNT(*) AS cnt,
                    COALESCE(SUM(duration_ms), 0)::bigint AS duration_ms_sum,
                    COUNT(duration_ms) AS duration_ms_count,
                    ROW_NUMBER() OVER (ORDER BY COUNT(*) DESC, app_id, resource_id, operation, outcome) AS rn
               FROM resource_requests
              GROUP BY app_id, resource_id, operation, outcome
         )
         SELECT app_id, resource_id, operation, outcome, cnt, duration_ms_sum, duration_ms_count
           FROM ranked WHERE rn <= $1
         UNION ALL
         SELECT $2, $2, $2, $2, SUM(cnt)::bigint, SUM(duration_ms_sum)::bigint, SUM(duration_ms_count)::bigint
           FROM ranked WHERE rn > $1 HAVING COUNT(*) > 0
          ORDER BY app_id, resource_id, operation, outcome",
    )
    .bind(max_series)
    .bind(OTHER)
    .fetch_all(db)
    .await?;

    let paid = sqlx::query_as(
        "WITH ranked AS (
             SELECT app_id, resource_id,
                    COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                    COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                    COALESCE(SUM(cost_micros), 0)::bigint AS cost_micros,
                    ROW_NUMBER() OVER (ORDER BY COALESCE(SUM(cost_micros), 0) DESC, app_id, resource_id) AS rn
               FROM paid_operations
              GROUP BY app_id, resource_id
         )
         SELECT app_id, resource_id, input_tokens, output_tokens, cost_micros
           FROM ranked WHERE rn <= $1
         UNION ALL
         SELECT $2, $2, SUM(input_tokens)::bigint, SUM(output_tokens)::bigint, SUM(cost_micros)::bigint
           FROM ranked WHERE rn > $1 HAVING COUNT(*) > 0
          ORDER BY app_id, resource_id",
    )
    .bind(max_series)
    .bind(OTHER)
    .fetch_all(db)
    .await?;

    let hits = sqlx::query_as(
        "WITH ranked AS (
             SELECT policy_id, stage, action, COUNT(*) AS cnt,
                    ROW_NUMBER() OVER (ORDER BY COUNT(*) DESC, policy_id, stage, action) AS rn
               FROM guardrail_hits
              GROUP BY policy_id, stage, action
         )
         SELECT policy_id, stage, action, cnt FROM ranked WHERE rn <= $1
         UNION ALL
         SELECT $2, $2, $2, SUM(cnt)::bigint FROM ranked WHERE rn > $1 HAVING COUNT(*) > 0
          ORDER BY policy_id, stage, action",
    )
    .bind(max_series)
    .bind(OTHER)
    .fetch_all(db)
    .await?;
    Ok((reqs, paid, hits))
}

const SNAPSHOT_TTL: Duration = Duration::from_secs(5);

type SnapshotInflight = watch::Sender<Option<Result<Arc<str>, ApiError>>>;

#[derive(Default)]
struct SnapshotCacheState {
    cached: Option<(Instant, Arc<str>)>,
    inflight: Option<Arc<SnapshotInflight>>,
}

#[derive(Default)]
pub(crate) struct SnapshotCache(Mutex<SnapshotCacheState>);

struct SnapshotRefreshGuard<'a> {
    cache: &'a Mutex<SnapshotCacheState>,
    tx: Option<Arc<SnapshotInflight>>,
}

impl SnapshotRefreshGuard<'_> {
    fn clear_inflight(state: &mut SnapshotCacheState, tx: &Arc<SnapshotInflight>) {
        if state.inflight.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, tx)) {
            state.inflight = None;
        }
    }

    fn finish(mut self, res: &Result<Arc<str>, ApiError>, now: Instant) {
        if let Some(tx) = self.tx.take() {
            let mut state = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Ok(snapshot) = res
                && state.cached.as_ref().is_none_or(|(at, _)| *at <= now)
            {
                state.cached = Some((now, Arc::clone(snapshot)));
            }
            Self::clear_inflight(&mut state, &tx);
            let _ = tx.send(Some(res.clone()));
        }
    }
}

impl Drop for SnapshotRefreshGuard<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let mut state = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            Self::clear_inflight(&mut state, &tx);
        }
    }
}

impl SnapshotCache {
    async fn get<F>(&self, mut load: impl FnMut() -> F) -> Result<Arc<str>, ApiError>
    where
        F: Future<Output = Result<String, sqlx::Error>>,
    {
        loop {
            enum NextStep {
                Wait(watch::Receiver<Option<Result<Arc<str>, ApiError>>>),
                Fetch(Arc<SnapshotInflight>),
            }
            let step = {
                let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
                if let Some((_, snapshot)) = state
                    .cached
                    .as_ref()
                    .filter(|(at, _)| at.elapsed() < SNAPSHOT_TTL)
                {
                    return Ok(Arc::clone(snapshot));
                }
                if let Some(tx) = state.inflight.as_ref() {
                    NextStep::Wait(tx.subscribe())
                } else {
                    let (tx, _) = watch::channel(None);
                    let tx = Arc::new(tx);
                    state.inflight = Some(Arc::clone(&tx));
                    NextStep::Fetch(tx)
                }
            };
            match step {
                NextStep::Wait(mut rx) => {
                    if let Ok(val) = rx.wait_for(Option::is_some).await
                        && let Some(res) = val.as_ref().cloned()
                    {
                        return res;
                    }
                    // The inflight leader was dropped before publishing; retry cleanly.
                }
                NextStep::Fetch(tx) => {
                    let guard = SnapshotRefreshGuard {
                        cache: &self.0,
                        tx: Some(tx),
                    };
                    let res = load().await.map(Arc::<str>::from).map_err(ApiError::from);
                    guard.finish(&res, Instant::now());
                    return res;
                }
            }
        }
    }
}

async fn retained_exposition(db: &PgPool) -> Result<String, sqlx::Error> {
    let (reqs, paid, hits) = load_retained_metrics(db, MAX_SERIES as i64).await?;

    // The four simple counts share one round trip.
    let (active_keys, enabled_routes, enabled_prompts, stored_threads): (i64, i64, i64, i64) =
        sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM api_keys
                      WHERE revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now()))::bigint,
                    (SELECT COUNT(*) FROM model_routes WHERE enabled)::bigint,
                    (SELECT COUNT(*) FROM prompts WHERE enabled)::bigint,
                    (SELECT COUNT(*) FROM threads)::bigint",
        )
        .fetch_one(db)
        .await?;
    let period = period_of(time::OffsetDateTime::now_utc());
    let budgets: Vec<BudgetUtilRow> = sqlx::query_as(concat!(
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
                       ",
        held_cost!(),
        " AS cost
                  FROM paid_operations
                 WHERE ",
        held_states!(),
        "
                 GROUP BY app_id
           ) h ON h.app_id = b.app_id
          ORDER BY b.app_id",
    ))
    .bind(period)
    .fetch_all(db)
    .await?;

    let mut out = String::with_capacity(4096);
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

    Ok(out)
}

/// `GET /api/v1/admin/metrics`: Prometheus text exposition metrics for operator scraping.
#[utoipa::path(get, path = "/api/v1/admin/metrics", tag = "usage", responses((status = 200, description = "Prometheus exposition metrics", content_type = "text/plain", body = String), (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody)))]
pub async fn prometheus(AxState(state): AxState<State>, _op: Operator) -> ApiResult<Response> {
    let db = &state.kernel.db;
    let snap = state.metrics.snapshot();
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

    out.push_str(&state.metrics.retained.get(|| retained_exposition(db)).await?);
    state.target_health.write_prometheus(&mut out);
    state.telemetry.write_prometheus(&mut out);

    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        out,
    )
        .into_response())
}
