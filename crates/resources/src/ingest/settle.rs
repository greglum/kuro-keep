//! Atomic billing settlement and job updates for completed provider calls.

use kernel::{ApiError, ApiResult, Code};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::store::mark_job_failed;
use crate::{
    accounting::cost_micros,
    config::Pricing,
    ledger::{self, Terminal},
    model::EmbedResult,
    process_metrics::ProcessMetrics,
    requests,
};

#[must_use = "callers must check whether settlement was confirmed or unconfirmed"]
enum SettleOutcome {
    Confirmed(Option<ApiError>),
    Unconfirmed,
}

async fn finish_unconfirmed(db: &PgPool, metrics: &ProcessMetrics, request_id: Uuid) -> ApiError {
    let err = ApiError::new(Code::Unavailable).request(request_id);
    requests::finish(db, metrics, request_id, err.code.as_str()).await;
    err
}

struct EmbedFailure<'a> {
    msg: (&'a str, &'a str),
    default_code: Code,
    default_outcome: Option<&'a str>,
}

async fn finish_failed_embed(
    db: &PgPool,
    metrics: &ProcessMetrics,
    request_id: Uuid,
    terminal: Terminal,
    usage_json: Option<&Value>,
    failure: EmbedFailure<'_>,
) -> ApiResult<ApiError> {
    let SettleOutcome::Confirmed(recorded) = settle_and_record_embed(
        db,
        metrics,
        request_id,
        terminal,
        None,
        usage_json,
        Some(failure.msg),
    )
    .await?
    else {
        return Ok(finish_unconfirmed(db, metrics, request_id).await);
    };
    let finish_code = recorded
        .as_ref()
        .map(|e| e.code.as_str())
        .or(failure.default_outcome)
        .unwrap_or(failure.default_code.as_str());
    requests::finish(db, metrics, request_id, finish_code).await;
    Ok(recorded.unwrap_or_else(|| ApiError::new(failure.default_code)))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn settle_embed_outcome(
    db: &PgPool,
    metrics: &ProcessMetrics,
    request_id: Uuid,
    bound: (i64, i64),
    pricing: Option<Pricing>,
    chunks_len: usize,
    expected_dims: usize,
    result: Result<EmbedResult, (bool, &'static str)>,
) -> ApiResult<()> {
    match result {
        Ok(embedded) => {
            if embedded.input_tokens < 0 {
                return Err(fail_invalid_usage(db, metrics, request_id, bound, pricing).await?);
            }
            let terminal = Terminal::Settled {
                input: embedded.input_tokens,
                output: 0,
                cost: pricing.map(|p| cost_micros(&p, embedded.input_tokens, 0)),
            };
            let mut usage = terminal.usage();
            if let Some(n) = embedded.native.to_json() {
                usage["native"] = n;
            }
            let valid = embedded.vectors.len() == chunks_len
                && embedded
                    .vectors
                    .iter()
                    .all(|v| v.len() == expected_dims && v.iter().all(|x| x.is_finite()));
            if !valid {
                return Err(finish_failed_embed(
                    db,
                    metrics,
                    request_id,
                    terminal,
                    Some(&usage),
                    EmbedFailure {
                        msg: (
                            "upstream_failed",
                            "Embedding provider returned invalid vector shape.",
                        ),
                        default_code: Code::UpstreamFailed,
                        default_outcome: None,
                    },
                )
                .await?);
            }
            match settle_and_record_embed(
                db,
                metrics,
                request_id,
                terminal,
                Some(&embedded.vectors),
                Some(&usage),
                None,
            )
            .await
            {
                Ok(SettleOutcome::Confirmed(_)) => Ok(()),
                Ok(SettleOutcome::Unconfirmed) => Err(finish_unconfirmed(db, metrics, request_id).await),
                Err(e) => {
                    tracing::error!(request_id = %request_id, "failed atomic embed settlement");
                    Err(e)
                }
            }
        }
        Err((no_charge, reason)) => {
            let terminal = if no_charge {
                Terminal::NoCharge
            } else {
                Terminal::unresolved(reason, None, bound, pricing)
            };
            let failure = if no_charge {
                (
                    "released_no_charge",
                    "Embedding failed without charge; retry with a new Idempotency-Key.",
                )
            } else {
                (
                    "upstream_failed",
                    "Embedding provider failed after dispatch; check Operations ledger before retrying.",
                )
            };
            Err(finish_failed_embed(
                db,
                metrics,
                request_id,
                terminal,
                None,
                EmbedFailure {
                    msg: failure,
                    default_code: Code::UpstreamFailed,
                    default_outcome: None,
                },
            )
            .await?)
        }
    }
}

/// Confirm the terminal ledger state and update the ingest job in the same transaction.
/// An already failed job keeps its recorded error, which is returned to the caller.
async fn settle_and_record_embed(
    db: &PgPool,
    metrics: &ProcessMetrics,
    request_id: Uuid,
    terminal: Terminal,
    vectors: Option<&[Vec<f32>]>,
    usage_json: Option<&Value>,
    failure: Option<(&str, &str)>,
) -> ApiResult<SettleOutcome> {
    let mut tx = db.begin().await?;
    let finished = ledger::finish(&mut *tx, request_id, terminal).await?;
    let confirmed = if finished.changed {
        true
    } else {
        let persisted: Option<String> =
            sqlx::query_scalar("SELECT state FROM paid_operations WHERE request_id = $1 FOR SHARE")
                .bind(request_id)
                .fetch_optional(&mut *tx)
                .await?;
        let matches = persisted.as_deref() == Some(terminal.state());
        if !matches {
            tracing::error!(
                request_id = %request_id,
                target_state = terminal.state(),
                persisted_state = ?persisted,
                "could not confirm ingest ledger terminal state"
            );
        }
        matches
    };
    if !confirmed {
        return Ok(SettleOutcome::Unconfirmed);
    }
    let recorded = match (vectors, usage_json, failure) {
        (Some(vecs), Some(usage), None) => {
            let pending_vectors = serde_json::to_value(vecs).map_err(ApiError::internal)?;
            sqlx::query(
                "UPDATE corpus_ingest_jobs
                    SET state = 'embedded', pending_vectors = $2, usage_json = $3, updated_at = now()
                  WHERE request_id = $1 AND state = 'pending'",
            )
            .bind(request_id)
            .bind(pending_vectors)
            .bind(usage)
            .execute(&mut *tx)
            .await?;
            // A job that is no longer `pending` is answered by `commit_job`.
            None
        }
        _ => {
            let (code, msg) =
                failure.unwrap_or(("upstream_failed", "Embedding failed before vector persistence."));
            mark_job_failed(&mut tx, request_id, code, msg).await?
        }
    };
    tx.commit().await?;
    if let Some(settled) = finished.settled {
        metrics.record_settled(&settled);
    }
    Ok(SettleOutcome::Confirmed(recorded))
}

pub(super) async fn release_dispatch_failed(
    db: &PgPool,
    metrics: &ProcessMetrics,
    request_id: Uuid,
    code: Code,
    outcome: &str,
) -> ApiResult<ApiError> {
    finish_failed_embed(
        db,
        metrics,
        request_id,
        Terminal::NoCharge,
        None,
        EmbedFailure {
            msg: (
                code.as_str(),
                "Embedding was not dispatched and incurred no charge; retry with a new Idempotency-Key.",
            ),
            default_code: code,
            default_outcome: Some(outcome),
        },
    )
    .await
}

pub(super) async fn fail_invalid_usage(
    db: &PgPool,
    metrics: &ProcessMetrics,
    request_id: Uuid,
    bound: (i64, i64),
    pricing: Option<Pricing>,
) -> ApiResult<ApiError> {
    finish_failed_embed(
        db,
        metrics,
        request_id,
        Terminal::unresolved("invalid_usage", None, bound, pricing),
        None,
        EmbedFailure {
            msg: (
                "upstream_failed",
                "Embedding provider returned negative input_tokens usage.",
            ),
            default_code: Code::UpstreamFailed,
            default_outcome: None,
        },
    )
    .await
}
