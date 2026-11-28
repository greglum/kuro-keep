//! Admission accounting: idempotency keys, estimates and the reservation transaction.
//!
//! Estimator: tokens = `input_tokens` + max_tokens (0 for embeddings). Cost uses the revision's
//! pricing in micro-dollars per million tokens, rounded up, or a managed search's flat
//! per-query price. Estimates are holds, not invoices; settlement replaces them with
//! provider-reported usage. An unresolved token-priced operation holds the most it can still be
//! billed instead (`ledger::Terminal::unresolved`), from the request's byte bound
//! (`request_input_bound`) and any usage reported before the end; managed search retains its
//! fixed per-query price.

use kernel::{ApiError, ApiResult, Code, Kernel, sha256_hex};
use sqlx::PgConnection;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::{config::Pricing, model::GenerateRequest};

const KEY_WINDOW_FIX: &str =
    "The key's time is outside the accepted window; make a new key with the current Unix time.";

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

/// Chat formatting adds tokens around each message and primes the reply. OpenAI's cookbook
/// ("How to count tokens with tiktoken", section 6) counts 3 per message plus its role (1 for
/// `user`, `system` or `assistant`), and 3 for the reply priming.
pub const TOKENS_PER_MESSAGE: i64 = 4;
pub const TOKENS_PER_REPLY: i64 = 3;

/// Tokens for plain text, an estimate shaped like a BPE pre-tokenizer, which splits letters from
/// digits and keeps digits in groups of at most three: each run of ASCII letters at four bytes a
/// token (at least one), each run of digits at three, extra spaces after the first at four,
/// every other ASCII byte (punctuation, newlines) and every byte of non-ASCII text as a token.
/// Byte-level BPE never yields more tokens than the text has bytes (tiktoken README), so the
/// byte-per-token classes are bounds; letter runs are not (a rare word can split finer), so
/// settled usage, not this estimate, is what an app pays.
pub fn text_tokens<'a>(texts: impl IntoIterator<Item = &'a str>) -> i64 {
    #[derive(PartialEq, Clone, Copy)]
    enum Run {
        Letters,
        Digits,
        Spaces,
        Other,
    }
    fn close(run: Option<Run>, len: usize) -> usize {
        match run {
            Some(Run::Letters) => len.div_ceil(4),
            Some(Run::Digits) => len.div_ceil(3),
            Some(Run::Spaces) => (len - 1).div_ceil(4),
            Some(Run::Other) | None => 0,
        }
    }
    let mut total = 0usize;
    for text in texts {
        let (mut run, mut len) = (None, 0usize);
        for b in text.bytes() {
            let class = if b.is_ascii_alphabetic() {
                Run::Letters
            } else if b.is_ascii_digit() {
                Run::Digits
            } else if b == b' ' {
                Run::Spaces
            } else {
                Run::Other
            };
            if class == Run::Other {
                total = total.saturating_add(close(run, len)).saturating_add(1);
                (run, len) = (None, 0);
            } else if run == Some(class) {
                len += 1;
            } else {
                total = total.saturating_add(close(run, len));
                (run, len) = (Some(class), 1);
            }
        }
        total = total.saturating_add(close(run, len));
    }
    i64::try_from(total).unwrap_or(i64::MAX)
}

/// Tokens for a chat request: each message's text and overhead, plus the reply priming.
pub fn chat_tokens<'a>(messages: impl IntoIterator<Item = &'a str>) -> i64 {
    messages
        .into_iter()
        .map(|m| text_tokens([m]).saturating_add(TOKENS_PER_MESSAGE))
        .fold(TOKENS_PER_REPLY, i64::saturating_add)
}

/// The most input tokens a text can bill: byte-level BPE never yields more tokens than the text
/// has bytes (tiktoken README). Holds a call that ends without reported usage.
pub fn text_bound<'a>(texts: impl IntoIterator<Item = &'a str>) -> i64 {
    texts
        .into_iter()
        .map(|t| i64::try_from(t.len()).unwrap_or(i64::MAX))
        .fold(0, i64::saturating_add)
}

/// `text_bound` for a chat request as sent: each message (the system instruction is one) with
/// its overhead, the reply priming and a decision's response schema, counted as `chat_tokens`
/// and `paid::reserve_in` count them.
pub fn request_input_bound(req: &GenerateRequest) -> i64 {
    let messages = req
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .chain(req.system.as_deref())
        .map(|m| text_bound([m]).saturating_add(TOKENS_PER_MESSAGE))
        .fold(TOKENS_PER_REPLY, i64::saturating_add);
    let schema = req
        .response_schema
        .as_ref()
        .map_or(0, |s| text_bound([s.schema.to_string().as_str()]));
    messages.saturating_add(schema)
}

pub fn estimate_tokens(input_tokens: i64, max_tokens: u32) -> i64 {
    input_tokens.saturating_add(i64::from(max_tokens))
}

pub fn cost_micros(p: &Pricing, input: i64, output: i64) -> i64 {
    let micros = i128::from(input) * i128::from(p.input_micros_per_mtok)
        + i128::from(output) * i128::from(p.output_micros_per_mtok);
    i64::try_from((micros + 999_999) / 1_000_000).unwrap_or(i64::MAX)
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
        (_, Some(p)) => Some(cost_micros(&p, r.est_tokens - r.est_output, r.est_output)),
        (None, None) => None,
    };

    let period = period_of(OffsetDateTime::now_utc());
    // One statement reads the app's settled total and its holds, so a concurrent settle (which
    // does not take the budget row lock) is seen either as its hold or as its usage, never both
    // or neither. Holds count whatever their period until they are resolved.
    let (used_tokens, used_cost, open): (i64, i64, i64) = sqlx::query_as(
        "SELECT (COALESCE(t.settled_tokens, 0) + h.tokens)::bigint,
                (COALESCE(t.settled_cost_micros, 0) + h.cost)::bigint,
                h.open
           FROM (SELECT COALESCE(SUM(est_tokens), 0) AS tokens,
                        COALESCE(SUM(COALESCE(est_cost_micros, 0)), 0) AS cost,
                        COUNT(*) FILTER (WHERE state IN ('reserved', 'dispatched')) AS open
                   FROM paid_operations
                  WHERE app_id = $2 AND state IN ('reserved', 'dispatched', 'unresolved')) h
           LEFT JOIN paid_app_period_totals t ON t.app_id = $2 AND t.period = $1",
    )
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
/// Settled cost comes from the apps' running totals for the period (`paid_app_period_totals`,
/// kept by `ledger` in the statement that settles a row), so the check sums one row per app and
/// the open and unresolved holds, a few rows found by an index on `state`, instead of the whole
/// month. One statement reads both, so a settle is seen either as its hold or as its cost, never
/// both or neither.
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

#[cfg(test)]
mod tests {
    use super::{chat_tokens, text_tokens};

    #[test]
    fn estimates_never_fall_below_one_token_per_non_word_character() {
        assert_eq!(text_tokens(["hello world"]), 4);
        assert_eq!(text_tokens(["a1a1a1"]), 6, "letters and digits split apart");
        assert_eq!(text_tokens(["a b c"]), 3, "one letter after each space");
        assert_eq!(text_tokens(["1234567"]), 3, "digits in groups of three");
        assert_eq!(text_tokens(["{\"a\":1}"]), 7, "punctuation counts a token each");
        let cjk = "東京都の天気は晴れです";
        assert!(text_tokens([cjk]) >= cjk.chars().count() as i64);
        assert!(text_tokens(["🙂🙂"]) >= 2);
        assert_eq!(
            chat_tokens(["hello world"]),
            4 + 4 + 3,
            "message overhead and reply priming"
        );
    }
}
