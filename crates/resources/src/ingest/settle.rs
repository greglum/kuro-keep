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
                settle_and_record_embed(
                    db,
                    metrics,
                    request_id,
                    terminal,
                    None,
                    Some(&usage),
                    Some((
                        "upstream_failed",
                        "Embedding provider returned invalid vector shape.",
                    )),
                )
                .await?;
                requests::finish(db, metrics, request_id, Code::UpstreamFailed.as_str()).await;
                return Err(ApiError::new(Code::UpstreamFailed));
            }
            if let Err(e) = settle_and_record_embed(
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
                tracing::error!(request_id = %request_id, "failed atomic embed settlement");
                return Err(e);
            }
            Ok(())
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
            settle_and_record_embed(db, metrics, request_id, terminal, None, None, Some(failure)).await?;
            requests::finish(db, metrics, request_id, Code::UpstreamFailed.as_str()).await;
            Err(ApiError::new(Code::UpstreamFailed))
        }
    }
}

/// Atomically settle/finalize `paid_operations` AND update `corpus_ingest_jobs` in ONE control-DB
/// transaction, eliminating any window where embedding spend is settled without saved vectors.
async fn settle_and_record_embed(
    db: &PgPool,
    metrics: &ProcessMetrics,
    request_id: Uuid,
    terminal: Terminal,
    vectors: Option<&[Vec<f32>]>,
    usage_json: Option<&Value>,
    failure: Option<(&str, &str)>,
) -> ApiResult<()> {
    let mut tx = db.begin().await?;
    let finished = ledger::finish(&mut *tx, request_id, terminal).await?;
    match (vectors, usage_json, failure) {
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
        }
        _ => {
            let (code, msg) =
                failure.unwrap_or(("upstream_failed", "Embedding failed before vector persistence."));
            mark_job_failed(&mut tx, request_id, code, msg).await?;
        }
    }
    tx.commit().await?;
    if let Some(settled) = finished.settled {
        metrics.record_settled(&settled);
    }
    Ok(())
}

pub(super) async fn release_dispatch_failed(
    db: &PgPool,
    metrics: &ProcessMetrics,
    request_id: Uuid,
    code: Code,
    outcome: &str,
) -> ApiResult<()> {
    settle_and_record_embed(
        db,
        metrics,
        request_id,
        Terminal::NoCharge,
        None,
        None,
        Some((
            code.as_str(),
            "Embedding was not dispatched and incurred no charge; retry with a new Idempotency-Key.",
        )),
    )
    .await?;
    requests::finish(db, metrics, request_id, outcome).await;
    Ok(())
}

pub(super) async fn fail_invalid_usage(
    db: &PgPool,
    metrics: &ProcessMetrics,
    request_id: Uuid,
    bound: (i64, i64),
    pricing: Option<Pricing>,
) -> ApiResult<ApiError> {
    let terminal = Terminal::unresolved("invalid_usage", None, bound, pricing);
    settle_and_record_embed(
        db,
        metrics,
        request_id,
        terminal,
        None,
        None,
        Some((
            "upstream_failed",
            "Embedding provider returned negative input_tokens usage.",
        )),
    )
    .await?;
    requests::finish(db, metrics, request_id, Code::UpstreamFailed.as_str()).await;
    Ok(ApiError::new(Code::UpstreamFailed))
}
