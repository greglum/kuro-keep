//! Paid-operation state machine, guarded in SQL so each transition happens at most once:
//! `reserved -> dispatched -> settled | released_no_charge | unresolved`.
//! The owner task that dispatched an operation may still settle it once with provider-reported
//! usage after it was marked `unresolved` (for example by shutdown). Without usage, only an
//! operator reconciliation (with a reason, audited) resolves `unresolved`.

use sqlx::{PgExecutor, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
    Settled {
        input: i64,
        output: i64,
        cost: Option<i64>,
    },
    /// Proof that nothing reached the provider.
    NoCharge,
    Unresolved(&'static str),
}

impl Terminal {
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
            Self::Unresolved(_) => "unresolved",
        }
    }
}

/// Persist dispatch intent. Must commit before the provider call.
pub async fn mark_dispatched(db: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    let n = sqlx::query(
        "UPDATE paid_operations SET state = 'dispatched', dispatched_at = now()
          WHERE request_id = $1 AND state = 'reserved'",
    )
    .bind(id)
    .execute(db)
    .await?
    .rows_affected();
    Ok(n == 1)
}

/// Record the owner's terminal state. Returns whether this call changed the row.
pub async fn finish<'e>(db: impl PgExecutor<'e>, id: Uuid, t: Terminal) -> Result<bool, sqlx::Error> {
    let q = match t {
        Terminal::Settled { input, output, cost } => sqlx::query(
            "UPDATE paid_operations
                SET state = 'settled', input_tokens = $2, output_tokens = $3, cost_micros = $4,
                    finished_at = now()
              WHERE request_id = $1 AND state IN ('dispatched', 'unresolved')",
        )
        .bind(id)
        .bind(input)
        .bind(output)
        .bind(cost),
        Terminal::NoCharge => sqlx::query(
            "UPDATE paid_operations SET state = 'released_no_charge', finished_at = now()
              WHERE request_id = $1 AND state IN ('reserved', 'dispatched')",
        )
        .bind(id),
        Terminal::Unresolved(reason) => sqlx::query(
            "UPDATE paid_operations SET state = 'unresolved', unresolved_reason = $2, finished_at = now()
              WHERE request_id = $1 AND state IN ('reserved', 'dispatched')",
        )
        .bind(id)
        .bind(reason),
    };
    Ok(q.execute(db).await?.rows_affected() == 1)
}

/// Every open operation becomes `unresolved` with `reason`: startup recovery
/// (`process_restart`) and the end of shutdown (`shutdown`). Nothing is redispatched.
pub async fn mark_open_unresolved(db: &PgPool, reason: &str) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE paid_operations SET state = 'unresolved', unresolved_reason = $1, finished_at = now()
          WHERE state IN ('reserved', 'dispatched')",
    )
    .bind(reason)
    .execute(db)
    .await?
    .rows_affected())
}
