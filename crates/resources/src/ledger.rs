#![deny(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::float_arithmetic,
    clippy::indexing_slicing
)]

//! Paid-operation state machine, guarded in SQL so each transition happens at most once:
//! `reserved -> dispatched -> settled | released_no_charge | unresolved`.
//! The owner task that dispatched an operation may still settle it once with provider-reported
//! usage after it was marked `unresolved` (for example by shutdown). Without usage, only an
//! operator reconciliation (`reconcile`, with a reason, audited by the caller) resolves
//! `unresolved`.

use kernel::{
    ApiResult, Code,
    serve_fence::{ServeFence, begin_fenced_tx},
};
use serde_json::Value;
use sqlx::{PgExecutor, PgPool};
use uuid::Uuid;

use crate::{
    accounting::{held_cost, held_states, period_of, reservation_cost_micros, settled_cost_micros},
    config::Pricing,
    model::TokenBreakdown,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
    Settled {
        input: i64,
        output: i64,
        cost: Option<i64>,
    },
    /// Proof that nothing reached the provider.
    NoCharge,
    Unresolved {
        reason: &'static str,
        /// The hold becomes this. It never settles.
        floor: Floor,
    },
}

/// Tokens and cost an unresolved operation holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Floor {
    pub tokens: i64,
    pub cost: Option<i64>,
}

impl Floor {
    pub fn from_bound(bound: (i64, i64), pricing: Option<Pricing>) -> Self {
        Self {
            tokens: bound.0.saturating_add(bound.1),
            cost: pricing.map(|p| reservation_cost_micros(&p, bound.0, bound.1)),
        }
    }
}

impl Terminal {
    /// `unresolved` for `reason`, holding the most the call could still be billed. `bound` is
    /// `(input bytes and overheads, output cap)`: the admission estimate can undercount input.
    /// Without reported usage the hold is `bound`. A partial report may not be final, so each
    /// component keeps the larger of its reported value and its request bound.
    pub fn unresolved(
        reason: &'static str,
        usage: Option<(i64, i64)>,
        bound: (i64, i64),
        pricing: Option<Pricing>,
    ) -> Self {
        let (input, output) = match usage {
            None => bound,
            Some((input, output)) => (input.max(bound.0), output.max(bound.1)),
        };
        Self::Unresolved {
            reason,
            floor: Floor::from_bound((input, output), pricing),
        }
    }

    /// The SSE/JSON `usage` object: known tokens and cost, or nulls, plus the billing state.
    pub fn usage(&self) -> serde_json::Value {
        let (input, output, cost) = match *self {
            Self::Settled { input, output, cost } => (Some(input), Some(output), cost),
            _ => (None, None, None),
        };
        serde_json::json!({ "input_tokens": input, "output_tokens": output, "cost_micros": cost, "state": self.state() })
    }

    pub fn state(&self) -> &'static str {
        match self {
            Self::Settled { .. } => "settled",
            Self::NoCharge => "released_no_charge",
            Self::Unresolved { .. } => "unresolved",
        }
    }
}

/// Outcome of attempting to persist dispatch intent before calling an upstream provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "callers must release and abort dispatch when mark_dispatched is Stale"]
pub enum DispatchIntent {
    Marked,
    Stale,
}

/// Persist dispatch intent and the worst-case recovery hold. Must commit before the provider call.
pub async fn mark_dispatched(
    db: &PgPool,
    id: Uuid,
    floor: Option<Floor>,
) -> Result<DispatchIntent, sqlx::Error> {
    let n = sqlx::query(
        "UPDATE paid_operations
            SET state = 'dispatched', dispatched_at = now(),
                recovery_tokens = $2, recovery_cost_micros = $3
          WHERE request_id = $1 AND state = 'reserved'",
    )
    .bind(id)
    .bind(floor.map(|f| f.tokens))
    .bind(floor.and_then(|f| f.cost))
    .execute(db)
    .await?
    .rows_affected();
    Ok(if n == 1 {
        DispatchIntent::Marked
    } else {
        DispatchIntent::Stale
    })
}

/// Follows a `moved AS (UPDATE paid_operations ... RETURNING app_id, resource_id, period, state,
/// input_tokens, output_tokens, cost_micros)` CTE: adds the tokens and cost of a row that became
/// `settled` to its app's running total for its period in the same statement, so the total and the
/// row commit together, and returns the transitioned row. Every transition into `settled` goes
/// through it; a settled row never changes state, tokens or cost again.
const ADD_SETTLED: &str = ", total AS (
    INSERT INTO paid_app_period_totals AS t (app_id, period, settled_tokens, settled_cost_micros)
    SELECT app_id, period, COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0), COALESCE(cost_micros, 0)
      FROM moved WHERE state = 'settled'
    ON CONFLICT (app_id, period) DO UPDATE
       SET settled_tokens = t.settled_tokens + EXCLUDED.settled_tokens,
           settled_cost_micros = t.settled_cost_micros + EXCLUDED.settled_cost_micros)
  SELECT app_id, resource_id, state,
         COALESCE(input_tokens, 0)::bigint AS input_tokens,
         COALESCE(output_tokens, 0)::bigint AS output_tokens,
         COALESCE(cost_micros, 0)::bigint AS cost_micros
    FROM moved";

/// What `moved` returns for `ADD_SETTLED`.
const MOVED: &str = "RETURNING app_id, resource_id, period, state, input_tokens, output_tokens, cost_micros";

/// Exact token and cost totals committed on a transition into `settled`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledRow {
    pub app_id: String,
    pub resource_id: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_micros: i64,
}

/// Outcome of a `ledger::finish` or `ledger::reconcile` state transition.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "callers must inspect confirmation and record settled metrics"]
pub struct Transition {
    pub changed: bool,
    pub settled: Option<SettledRow>,
}

#[derive(sqlx::FromRow)]
struct MovedRow {
    app_id: String,
    resource_id: String,
    state: String,
    input_tokens: i64,
    output_tokens: i64,
    cost_micros: i64,
}

impl MovedRow {
    fn into_transition(row: Option<Self>) -> Transition {
        match row {
            None => Transition {
                changed: false,
                settled: None,
            },
            Some(r) => Transition {
                changed: true,
                settled: (r.state == "settled").then_some(SettledRow {
                    app_id: r.app_id,
                    resource_id: r.resource_id,
                    input_tokens: r.input_tokens,
                    output_tokens: r.output_tokens,
                    cost_micros: r.cost_micros,
                }),
            },
        }
    }
}

/// Record the owner's terminal state. Returns whether this call changed the row, plus settled
/// totals when it transitioned into `settled`.
pub async fn finish<'e>(db: impl PgExecutor<'e>, id: Uuid, t: Terminal) -> Result<Transition, sqlx::Error> {
    let q = match t {
        Terminal::Settled { input, output, cost } => {
            let row: Option<MovedRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "WITH moved AS (
                   UPDATE paid_operations
                      SET state = 'settled', input_tokens = $2, output_tokens = $3, cost_micros = $4,
                          finished_at = now()
                    WHERE request_id = $1 AND state IN ('dispatched', 'unresolved')
                {MOVED}){ADD_SETTLED}"
            )))
            .bind(id)
            .bind(input)
            .bind(output)
            .bind(cost)
            .fetch_optional(db)
            .await?;
            return Ok(MovedRow::into_transition(row));
        }
        Terminal::NoCharge => sqlx::query(
            "UPDATE paid_operations SET state = 'released_no_charge', finished_at = now()
              WHERE request_id = $1 AND state IN ('reserved', 'dispatched')",
        )
        .bind(id),
        // The hold becomes the floor: the most the call can still be billed, which replaces the
        // admission estimate. Without pricing there is no cost hold to change.
        Terminal::Unresolved { reason, floor } => sqlx::query(
            "UPDATE paid_operations
                SET state = 'unresolved', unresolved_reason = $2, finished_at = now(),
                    est_tokens = $3, est_cost_micros = COALESCE($4, est_cost_micros)
              WHERE request_id = $1 AND state IN ('reserved', 'dispatched')",
        )
        .bind(id)
        .bind(reason)
        .bind(floor.tokens)
        .bind(floor.cost),
    };
    Ok(Transition {
        changed: q.execute(db).await?.rows_affected() == 1,
        settled: None,
    })
}

/// Result of attempting to persist a terminal paid-operation state with retries.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "callers must inspect confirmation before reporting success or no-charge release"]
pub struct FinishOutcome {
    pub transition: Option<Transition>,
    pub confirmed: bool,
}

/// Persist terminal state with brief idempotent retries on transient DB errors and verify that the
/// operation reached `terminal.state()` before reporting success.
pub async fn finish_and_record(
    db: &PgPool,
    metrics: &crate::process_metrics::ProcessMetrics,
    id: Uuid,
    terminal: Terminal,
) -> FinishOutcome {
    let target_state = terminal.state();
    for delay_ms in [0u64, 50, 150] {
        if delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
        match finish(db, id, terminal).await {
            Ok(res) => {
                if let Some(settled) = &res.settled {
                    metrics.record_settled(settled);
                }
                if res.changed {
                    return FinishOutcome {
                        transition: Some(res),
                        confirmed: true,
                    };
                }
                let persisted: Result<Option<String>, _> =
                    sqlx::query_scalar("SELECT state FROM paid_operations WHERE request_id = $1")
                        .bind(id)
                        .fetch_optional(db)
                        .await;
                let Ok(row) = persisted else { continue };
                let confirmed = row.as_deref() == Some(target_state);
                if !confirmed {
                    tracing::error!(request_id = %id, target_state, persisted_state = ?row, "could not record terminal state");
                }
                return FinishOutcome {
                    transition: Some(res),
                    confirmed,
                };
            }
            Err(_) => continue,
        }
    }
    tracing::error!(request_id = %id, target_state, "could not record terminal state");
    FinishOutcome {
        transition: None,
        confirmed: false,
    }
}

/// An operator's resolution of an `unresolved` operation.
#[derive(Debug, Clone, Copy)]
pub enum Reconcile {
    /// Usage the operator states; `cost` stays as recorded when `None`.
    Settled {
        input: i64,
        output: i64,
        cost: Option<i64>,
    },
    NoCharge,
}

/// Move one `unresolved` operation to `settled` or `released_no_charge`, recording who and why.
/// Returns whether this call changed the row (false when it is not `unresolved`), plus settled
/// totals when it transitioned into `settled`.
pub async fn reconcile<'e>(
    db: impl PgExecutor<'e>,
    id: Uuid,
    to: Reconcile,
    actor: Uuid,
    reason: &str,
) -> Result<Transition, sqlx::Error> {
    let (state, input, output, cost) = match to {
        Reconcile::Settled { input, output, cost } => ("settled", Some(input), Some(output), cost),
        Reconcile::NoCharge => ("released_no_charge", None, None, None),
    };
    let row: Option<MovedRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH moved AS (
           UPDATE paid_operations
              SET state = $2, input_tokens = COALESCE($3, input_tokens), output_tokens = COALESCE($4, output_tokens),
                  cost_micros = COALESCE($5, cost_micros), reconciled_by = $6, reconcile_reason = $7,
                  reconciled_at = now(), finished_at = COALESCE(finished_at, now())
            WHERE request_id = $1 AND state = 'unresolved'
        {MOVED}){ADD_SETTLED}"
    )))
    .bind(id)
    .bind(state)
    .bind(input)
    .bind(output)
    .bind(cost)
    .bind(actor)
    .bind(reason)
    .fetch_optional(db)
    .await?;
    Ok(MovedRow::into_transition(row))
}

/// Every open operation becomes `unresolved` with `reason`: startup recovery (`process_restart`)
/// and shutdown (`shutdown`), raising dispatched holds to any recovery floor while fenced.
pub async fn mark_open_unresolved(
    db: &PgPool,
    reason: &str,
    fence: Option<ServeFence>,
    tx_timeout: Option<std::time::Duration>,
) -> Result<Option<u64>, sqlx::Error> {
    let Some(mut tx) = begin_fenced_tx(db, fence, tx_timeout).await? else {
        return Ok(None);
    };
    let rows = sqlx::query(
        "UPDATE paid_operations SET state = 'unresolved', unresolved_reason = $1, finished_at = now(),
est_tokens = CASE WHEN state = 'dispatched' THEN GREATEST(est_tokens, COALESCE(recovery_tokens, est_tokens)) ELSE est_tokens END,
est_cost_micros = CASE WHEN state = 'dispatched' AND recovery_cost_micros IS NOT NULL THEN GREATEST(COALESCE(est_cost_micros, recovery_cost_micros), recovery_cost_micros) ELSE est_cost_micros END
WHERE state IN ('reserved', 'dispatched')",
    )
    .bind(reason)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(Some(rows))
}

/// Release `reserved` holds older than `older_than_secs` with no charge, at most `batch` per
/// call. The row never became `unresolved`, so `unresolved_reason` stays null; the caller logs
/// the count. A request dropped after its reservation committed but before its owner
/// task started leaves a `reserved` row no task will end; a live owner dispatches or releases its
/// hold well within that age. `reserved` means dispatch intent never committed, so nothing was
/// sent, and a late owner's `mark_dispatched` then matches no row. Run by the hourly retention.
/// Returns the released request ids (at most `batch`).
pub async fn mark_stale_reserved(
    db: &PgPool,
    older_than_secs: f64,
    batch: i64,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "UPDATE paid_operations SET state = 'released_no_charge', finished_at = now()
          WHERE state = 'reserved' AND request_id IN (
                SELECT request_id FROM paid_operations
                 WHERE state = 'reserved' AND reserved_at < now() - make_interval(secs => $1)
                 LIMIT $2)
          RETURNING request_id",
    )
    .bind(older_than_secs)
    .bind(batch)
    .fetch_all(db)
    .await
}

/// Period usage for each app, in the order given, in one query. Settled usage is the app's
/// running total for this period (`paid_app_period_totals`, updated as rows settle), so
/// the cost does not grow with the month's volume; only the open states from any period are read
/// row by row (`paid_operations_open`). Settled plus held cost is what `reserve` checks against
/// the cost limit.
pub(crate) async fn usage_summaries(db: &PgPool, apps: &[String]) -> ApiResult<Vec<Value>> {
    let period = period_of(time::OffsetDateTime::now_utc());
    let v: Vec<Value> = sqlx::query_scalar(concat!(
        "SELECT jsonb_build_object(
                  'app_id', a.app_id, 'period', $2::date,
                  'token_limit', b.token_limit, 'cost_limit_micros', b.cost_limit_micros,
                  'max_concurrent', b.max_concurrent,
                  'settled_tokens', COALESCE(t.settled_tokens, 0),
                  'settled_cost_micros', COALESCE(t.settled_cost_micros, 0),
                  'open_tokens', COALESCE(o.open_tokens, 0),
                  'unresolved_tokens', COALESCE(o.unresolved_tokens, 0),
                  'unresolved_count', o.unresolved_count,
                  'held_cost_micros', o.held_cost)
           FROM unnest($1::text[]) WITH ORDINALITY AS a(app_id, ord)
           LEFT JOIN app_budgets b ON b.app_id = a.app_id
           LEFT JOIN paid_app_period_totals t ON t.app_id = a.app_id AND t.period = $2
           CROSS JOIN LATERAL (
                 SELECT SUM(est_tokens) FILTER (WHERE state IN ('reserved', 'dispatched')) AS open_tokens,
                        SUM(est_tokens) FILTER (WHERE state = 'unresolved') AS unresolved_tokens,
                        COUNT(*) FILTER (WHERE state = 'unresolved') AS unresolved_count,
                        ",
        held_cost!(),
        " AS held_cost
                   FROM paid_operations
                  WHERE app_id = a.app_id AND ",
        held_states!(),
        ") o
          ORDER BY a.ord",
    ))
    .bind(apps)
    .bind(period)
    .fetch_all(db)
    .await?;
    Ok(v)
}

/// How a provider call ended (generate and decide), or why the client left (generate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Done,
    Failed { no_charge: bool },
    EndedEarly,
    Disconnected,
    SlowClient,
    ContentFilter,
    GuardrailError,
    UpstreamAborted,
    Deadline,
    Shutdown,
}

impl End {
    /// The ledger's terminal state after dispatch intent. Usage settles only a stream the
    /// provider ended with `Done`, with validated non-negative token totals, even after the
    /// client left: usage seen before a failure or deadline may not be the provider's final count.
    /// Only the provider's own proof that nothing was sent, with nothing streamed, releases
    /// without charge. `reason` names an unresolved end.
    pub(crate) fn terminal(
        self,
        usage: Option<(i64, i64)>,
        nothing_streamed: bool,
        reason: Self,
        bound: (i64, i64),
        pricing: Option<Pricing>,
        breakdown: TokenBreakdown,
    ) -> Terminal {
        let valid_usage = usage.filter(|&(i, o)| i >= 0 && o >= 0);
        match (valid_usage, self) {
            (Some((input, output)), Self::Done) => Terminal::Settled {
                input,
                output,
                cost: pricing.map(|p| settled_cost_micros(&p, input, output, breakdown)),
            },
            (None, Self::Failed { no_charge: true }) if nothing_streamed => Terminal::NoCharge,
            (usage, _) => Terminal::unresolved(reason.reason(), usage, bound, pricing),
        }
    }

    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Done => "no_usage",
            Self::Failed { .. } => "provider_error",
            Self::EndedEarly => "stream_ended",
            Self::Disconnected => "client_disconnect",
            Self::SlowClient => "slow_client",
            Self::ContentFilter => "content_filter",
            Self::GuardrailError => "guardrail_error",
            Self::UpstreamAborted => "upstream_failed",
            Self::Deadline => "deadline",
            Self::Shutdown => "shutdown",
        }
    }

    /// Request outcome: `ok`, a stable error code, or the client-side reason.
    pub(crate) fn outcome(self) -> &'static str {
        match self {
            Self::Done => "ok",
            Self::Failed { .. } | Self::EndedEarly | Self::Deadline | Self::UpstreamAborted => {
                Code::UpstreamFailed.as_str()
            }
            Self::Shutdown | Self::GuardrailError => Code::Unavailable.as_str(),
            Self::Disconnected | Self::SlowClient | Self::ContentFilter => self.reason(),
        }
    }
}

#[cfg(test)]
mod tests;
