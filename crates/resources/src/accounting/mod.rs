#![deny(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::float_arithmetic,
    clippy::indexing_slicing
)]

//! Admission accounting: idempotency keys, budget enforcement and the reservation transaction.
//!
//! Estimator and pricing math live in [`pricing`]. Estimates are holds, not invoices; settlement
//! replaces them with provider-reported usage. An unresolved token-priced operation holds the most
//! it can still be billed instead (`ledger::Terminal::unresolved`), from the request's byte bound
//! (`request_input_bound`) and any usage reported before the end; managed search retains its
//! fixed per-query price.

mod pricing;

use kernel::{ApiError, ApiResult, Code, Kernel, sha256_hex};
pub use pricing::{
    TOKENS_PER_MESSAGE, chat_input_tokens, chat_tokens, cost_micros, estimate_tokens, request_input_bound,
    reservation_cost_micros, settled_cost_micros, text_bound, text_tokens,
};
use sqlx::PgConnection;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::config::Pricing;

const KEY_WINDOW_FIX: &str =
    "The key's time is outside the accepted window; make a new key with the current Unix time.";

/// SQL for the rows that count against an app's allowance until they resolve. Admission and the
/// usage summary both use it and `held_cost`, so what is reported is what is enforced.
macro_rules! held_states {
    () => {
        "state IN ('reserved', 'dispatched', 'unresolved')"
    };
}

/// SQL for the cost those rows hold. A row with no estimate holds none.
macro_rules! held_cost {
    () => {
        "COALESCE(SUM(COALESCE(est_cost_micros, 0)), 0)"
    };
}
pub(crate) use {held_cost, held_states};

pub struct IdemKey {
    pub raw: String,
    pub issued: i64,
}

/// Parse `v1.<unix_seconds>.<random>` and enforce the age window and future skew.
pub fn parse_key(header: Option<&str>, kernel: &Kernel, now: i64) -> ApiResult<IdemKey> {
    let key_fix =
        "Send an Idempotency-Key header of the form v1.<unix_seconds>.<16-128 URL-safe characters>.";
    let raw =
        header.ok_or_else(|| ApiError::validation("Idempotency-Key header is required").fix(key_fix))?;
    let mut parts = raw.splitn(3, '.');
    let (Some("v1"), Some(secs), Some(random)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(ApiError::validation("Idempotency-Key must be v1.<unix_seconds>.<random>").fix(key_fix));
    };
    let issued: i64 = secs
        .parse()
        .map_err(|_| ApiError::validation("Idempotency-Key time is invalid").fix(key_fix))?;
    let random_ok = (16..=128).contains(&random.len())
        && random
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !random_ok {
        return Err(
            ApiError::validation("Idempotency-Key random part needs 16-128 URL-safe characters").fix(key_fix),
        );
    }
    let l = &kernel.config.limits;
    let window = i64::try_from(l.idempotency_window_secs).unwrap_or(i64::MAX);
    let skew = i64::try_from(l.idempotency_future_skew_secs).unwrap_or(i64::MAX);
    if issued < now.saturating_sub(window) || issued > now.saturating_add(skew) {
        return Err(ApiError::new(Code::KeyExpired).fix(KEY_WINDOW_FIX));
    }
    Ok(IdemKey {
        raw: raw.to_owned(),
        issued,
    })
}

pub fn request_hash(key: &IdemKey, op: &str, input_hash: &str, resource: &str, revision: i32) -> String {
    sha256_hex(format!("{}\n{op}\n{input_hash}\n{resource}\n{revision}", key.raw))
}

/// First day of the UTC month: the budget period.
pub fn period_of(now: OffsetDateTime) -> Date {
    now.date().replace_day(1).unwrap_or(now.date())
}

pub struct Reserve<'a> {
    pub request_id: Uuid,
    pub app: &'a str,
    pub principal: Uuid,
    pub resource: &'a str,
    pub revision: i32,
    pub operation: &'a str,
    pub key: &'a IdemKey,
    pub request_hash: String,
    pub est_tokens: i64,
    pub pricing: Option<Pricing>,
    pub est_output: i64,
    /// A fixed price for the whole operation (a managed search's per-query price), used instead
    /// of token pricing.
    pub flat_cost_micros: Option<i64>,
    pub api_key_id: Option<Uuid>,
    pub key_monthly_budget_micros: Option<i64>,
    /// Prior failed-no-charge request id in the same failover loop whose idempotency binding may
    /// atomically transfer to `request_id` inside this reservation transaction.
    pub failover_from: Option<Uuid>,
}

pub enum Reservation {
    New,
    /// Same key and same request: report the original, never dispatch again.
    Duplicate {
        request_id: Uuid,
        state: String,
    },
}

/// Check whether an `Idempotency-Key` already exists for `(app, principal)` before running
/// mutable preflight checks. Returns `Ok(Some((original_request_id, billing_state)))` on an
/// exact hash match, `Err(IdempotencyConflict)` on hash mismatch, or `Ok(None)` for a new key.
pub async fn lookup_duplicate(
    conn: &mut PgConnection,
    app: &str,
    principal: Uuid,
    key: &IdemKey,
    expected_hash: &str,
) -> ApiResult<Option<(Uuid, String)>> {
    let existing: Option<(String, Uuid)> = sqlx::query_as(
        "SELECT request_hash, request_id FROM idempotency_keys
          WHERE app_id = $1 AND principal_id = $2 AND key_hash = $3",
    )
    .bind(app)
    .bind(principal)
    .bind(sha256_hex(&key.raw))
    .fetch_optional(&mut *conn)
    .await?;
    let Some((hash, original)) = existing else {
        return Ok(None);
    };
    if hash != expected_hash {
        return Err(ApiError::new(Code::IdempotencyConflict).fix(
            "This key was used for a different request; send a new Idempotency-Key, or resend the original body unchanged.",
        ));
    }
    let state = sqlx::query_scalar::<_, String>("SELECT state FROM paid_operations WHERE request_id = $1")
        .bind(original)
        .fetch_optional(&mut *conn)
        .await?
        .unwrap_or_else(|| "unknown".into());
    Ok(Some((original, state)))
}

/// Inside the caller's transaction: lock the app's budget row, check the key, add the period's
/// settled usage (the app's running total) to every open or unresolved hold, and insert the
/// reservation only if the estimate fits.
pub async fn reserve(conn: &mut PgConnection, r: Reserve<'_>, kernel: &Kernel) -> ApiResult<Reservation> {
    let budget: Option<(i64, Option<i64>, i32)> = sqlx::query_as(
        "SELECT token_limit, cost_limit_micros, max_concurrent FROM app_budgets WHERE app_id = $1 FOR UPDATE",
    )
    .bind(r.app)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((token_limit, cost_limit, max_concurrent)) = budget else {
        return Err(ApiError::with_message(
            Code::AllowanceExhausted,
            "No allowance is configured for this app.",
        )
        .fix("Ask an operator to set this app's allowance (PUT /api/v1/admin/budgets/{app})."));
    };

    let window = i64::try_from(kernel.config.limits.idempotency_window_secs).unwrap_or(i64::MAX);
    let expires = OffsetDateTime::from_unix_timestamp(r.key.issued.saturating_add(window))
        .map_err(|_| ApiError::new(Code::KeyExpired).fix(KEY_WINDOW_FIX))?;
    let inserted = sqlx::query(
        "INSERT INTO idempotency_keys (app_id, principal_id, key_hash, request_hash, request_id, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
    )
    .bind(r.app)
    .bind(r.principal)
    .bind(sha256_hex(&r.key.raw))
    .bind(&r.request_hash)
    .bind(r.request_id)
    .bind(expires)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 0 {
        let (hash, original): (String, Uuid) = sqlx::query_as(
            "SELECT request_hash, request_id FROM idempotency_keys
              WHERE app_id = $1 AND principal_id = $2 AND key_hash = $3",
        )
        .bind(r.app)
        .bind(r.principal)
        .bind(sha256_hex(&r.key.raw))
        .fetch_one(&mut *conn)
        .await?;
        if hash != r.request_hash {
            return Err(ApiError::new(Code::IdempotencyConflict).fix(
                "This key was used for a different request; send a new Idempotency-Key, or resend the original body unchanged.",
            ));
        }
        let state =
            sqlx::query_scalar::<_, String>("SELECT state FROM paid_operations WHERE request_id = $1")
                .bind(original)
                .fetch_optional(&mut *conn)
                .await?
                .unwrap_or_else(|| "unknown".into());
        if r.failover_from == Some(original) && state == "released_no_charge" {
            let moved = sqlx::query(
                "UPDATE idempotency_keys
                    SET request_id = $1
                  WHERE app_id = $2 AND principal_id = $3 AND key_hash = $4 AND request_id = $5",
            )
            .bind(r.request_id)
            .bind(r.app)
            .bind(r.principal)
            .bind(sha256_hex(&r.key.raw))
            .bind(original)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if moved != 1 {
                return Ok(Reservation::Duplicate {
                    request_id: original,
                    state,
                });
            }
        } else {
            return Ok(Reservation::Duplicate {
                request_id: original,
                state,
            });
        }
    }

    let est_cost = match (cost_limit, r.pricing) {
        _ if r.flat_cost_micros.is_some() => r.flat_cost_micros,
        (Some(_), None) => {
            return Err(ApiError::with_message(
                Code::Unavailable,
                "Pricing is not configured for this model, so the app's cost limit cannot be enforced.",
            ));
        }
        (_, Some(p)) => Some(reservation_cost_micros(
            &p,
            r.est_tokens.saturating_sub(r.est_output),
            r.est_output,
        )),
        (None, None) => None,
    };

    let period = period_of(OffsetDateTime::now_utc());
    // One statement reads the app's settled total and its holds, so a concurrent settle (which
    // does not take the budget row lock) is seen either as its hold or as its usage, never both
    // or neither. Holds count whatever their period until they are resolved.
    let (used_tokens, used_cost, open): (i64, i64, i64) = sqlx::query_as(concat!(
        "SELECT (COALESCE(t.settled_tokens, 0) + h.tokens)::bigint,
                (COALESCE(t.settled_cost_micros, 0) + h.cost)::bigint,
                h.open
           FROM (SELECT COALESCE(SUM(est_tokens), 0) AS tokens,
                        ",
        held_cost!(),
        " AS cost,
                        COUNT(*) FILTER (WHERE state IN ('reserved', 'dispatched')) AS open
                   FROM paid_operations
                  WHERE app_id = $2 AND ",
        held_states!(),
        ") h
           LEFT JOIN paid_app_period_totals t ON t.app_id = $2 AND t.period = $1",
    ))
    .bind(period)
    .bind(r.app)
    .fetch_one(&mut *conn)
    .await?;
    if open >= i64::from(max_concurrent) {
        return Err(ApiError::new(Code::Overloaded).fix(
            "The app is at its max_concurrent limit of open paid operations; retry when one finishes.",
        ));
    }
    if used_tokens.saturating_add(r.est_tokens) > token_limit {
        return Err(ApiError::new(Code::AllowanceExhausted).fix(
            "The app's token_limit for this month is used up; lower max_tokens or the input, or ask an operator to raise it.",
        ));
    }
    if let (Some(limit), Some(cost)) = (cost_limit, est_cost)
        && used_cost.saturating_add(cost) > limit
    {
        return Err(ApiError::new(Code::AllowanceExhausted).fix(
            "The app's cost_limit_micros for this month is used up; lower max_tokens or the input, or ask an operator to raise it.",
        ));
    }
    principal_budget(conn, period, r.app, r.principal, r.est_tokens, est_cost).await?;
    if let Some(ceiling) = kernel.config.limits.model_monthly_cost_micros {
        deployment_ceiling(conn, period, est_cost.unwrap_or(0), ceiling).await?;
    }
    if let (Some(key_id), Some(key_cap)) = (r.api_key_id, r.key_monthly_budget_micros) {
        let Some(cost) = est_cost else {
            return Err(ApiError::with_message(
                Code::Unavailable,
                "Pricing is not configured for this model, so the API key's monthly spend limit cannot be enforced.",
            ));
        };
        api_key_budget(conn, period, key_id, cost, key_cap).await?;
    }
    sqlx::query(
        "INSERT INTO paid_operations
           (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state,
            est_tokens, est_cost_micros)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'reserved', $8, $9)",
    )
    .bind(r.request_id)
    .bind(r.app)
    .bind(r.principal)
    .bind(r.resource)
    .bind(r.revision)
    .bind(r.operation)
    .bind(period)
    .bind(r.est_tokens)
    .bind(est_cost)
    .execute(&mut *conn)
    .await?;
    Ok(Reservation::New)
}

/// Every app's cost obligations for `period`, counted as `reserve` counts one app's, must leave
/// room for `cost` under the deployment's monthly ceiling. One transaction lock serializes the
/// check across apps; it is taken after the app's budget row, as every reservation takes them.
async fn deployment_ceiling(conn: &mut PgConnection, period: Date, cost: i64, ceiling: u64) -> ApiResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(CEILING_LOCK)
        .execute(&mut *conn)
        .await?;
    let used: i64 = sqlx::query_scalar(
        "SELECT (COALESCE((SELECT SUM(settled_cost_micros) FROM paid_app_period_totals WHERE period = $1), 0)
               + COALESCE((SELECT SUM(COALESCE(est_cost_micros, 0)) FROM paid_operations
                            WHERE state IN ('reserved', 'dispatched', 'unresolved')), 0))::bigint",
    )
    .bind(period)
    .fetch_one(&mut *conn)
    .await?;
    if used.saturating_add(cost) > i64::try_from(ceiling).unwrap_or(i64::MAX) {
        tracing::warn!("paid call refused: deployment monthly model spend ceiling reached");
        return Err(ApiError::with_message(
            Code::AllowanceExhausted,
            "The deployment's model spend for this month is used up.",
        )
        .fix("Retry next month, or ask an operator to raise limits.model_monthly_cost_micros."));
    }
    Ok(())
}

/// Advisory lock key for `deployment_ceiling`.
const CEILING_LOCK: i64 = 0x6d77_6365_696c; // "mwceil"

/// Enforce an optional per-principal monthly token/cost cap inside the app's budget lock.
async fn principal_budget(
    conn: &mut PgConnection,
    period: Date,
    app: &str,
    principal: Uuid,
    est_tokens: i64,
    est_cost: Option<i64>,
) -> ApiResult<()> {
    let cap: Option<(i64, Option<i64>)> = sqlx::query_as(
        "SELECT token_limit, cost_limit_micros
           FROM principal_budgets
          WHERE app_id = $1 AND principal_id = $2
          FOR SHARE",
    )
    .bind(app)
    .bind(principal)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((token_limit, cost_limit)) = cap else {
        return Ok(());
    };
    if cost_limit.is_some() && est_cost.is_none() {
        return Err(ApiError::with_message(
            Code::Unavailable,
            "Pricing is not configured for this model, so this user's monthly spend limit cannot be enforced.",
        ));
    }
    let (used_tokens, used_cost): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(
                    CASE WHEN state = 'settled' THEN COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0)
                         ELSE est_tokens
                    END
                ), 0)::bigint,
                COALESCE(SUM(
                    CASE WHEN state = 'settled' THEN COALESCE(cost_micros, 0)
                         ELSE COALESCE(est_cost_micros, 0)
                    END
                ), 0)::bigint
           FROM paid_operations
          WHERE app_id = $1
            AND principal_id = $2
            AND ((state = 'settled' AND period = $3)
                 OR state IN ('reserved', 'dispatched', 'unresolved'))",
    )
    .bind(app)
    .bind(principal)
    .bind(period)
    .fetch_one(&mut *conn)
    .await?;
    if used_tokens.saturating_add(est_tokens) > token_limit {
        return Err(ApiError::with_message(
            Code::AllowanceExhausted,
            "Your monthly token limit for this app is used up.",
        )
        .fix("Lower max_tokens or input length, or ask an operator to raise your monthly allowance."));
    }
    if let (Some(limit), Some(cost)) = (cost_limit, est_cost)
        && used_cost.saturating_add(cost) > limit
    {
        return Err(ApiError::with_message(
            Code::AllowanceExhausted,
            "Your monthly spend limit for this app is used up.",
        )
        .fix("Wait for the monthly reset or ask an operator to raise your monthly spend limit."));
    }
    Ok(())
}

/// Enforce an optional per-key monthly microdollar ceiling serialized per key.
async fn api_key_budget(
    conn: &mut PgConnection,
    period: Date,
    key_id: Uuid,
    cost: i64,
    key_cap: i64,
) -> ApiResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('api_key:' || $1::text)::bigint)")
        .bind(key_id)
        .execute(&mut *conn)
        .await?;
    let used: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(
             CASE WHEN o.state = 'settled' THEN COALESCE(o.cost_micros, 0)
                  ELSE COALESCE(o.est_cost_micros, 0)
             END
         ), 0)::bigint
           FROM paid_operations o
           JOIN resource_requests q ON q.id = o.request_id
          WHERE q.api_key_id = $1
            AND ((o.state = 'settled' AND o.period = $2)
                 OR o.state IN ('reserved', 'dispatched', 'unresolved'))",
    )
    .bind(key_id)
    .bind(period)
    .fetch_one(&mut *conn)
    .await?;
    if used.saturating_add(cost) > key_cap {
        return Err(ApiError::with_message(
            Code::AllowanceExhausted,
            "The API key's monthly spend limit is used up.",
        )
        .fix("Wait for the monthly reset or raise this key's monthly budget."));
    }
    Ok(())
}
