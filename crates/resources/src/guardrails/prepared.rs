//! Pre-reservation input guardrail evaluation and deferred non-blocking hit recording.
//!
//! Ensures input policies run only after authorization and idempotency checks, re-checks
//! idempotency keys on `guardrail_lock` races, and commits non-blocking hits only once a caller
//! wins the unique paid reservation.

use std::sync::Arc;

use axum::response::Response;
use kernel::{ApiError, ApiResult, Code};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    cache::{AppPolicies, PolicyCache},
    engine::{EvalStage, MAX_EVAL_BYTES, PolicySpec, RuleHit},
    hits::{
        HitContext, check_lock_and_generation, record_hit_metrics, record_hits_and_enforce_locks,
        record_hits_and_enforce_locks_in,
    },
    runtime::{evaluate_input_parts, evaluate_texts_in_memory},
};
use crate::{
    accounting::{self, IdemKey},
    model::{Message, ResponseFormat, ToolDefinition},
    paid,
    process_metrics::ProcessMetrics,
    requests::{self, Ask},
    state::State,
};

/// Common caller identity shared by pre-reservation and output guardrail evaluations.
#[derive(Clone, Copy)]
pub(crate) struct GuardCaller<'a> {
    pub request_id: Uuid,
    pub app_id: &'a str,
    pub principal_id: Uuid,
    pub api_key_id: Option<Uuid>,
}

impl<'a> GuardCaller<'a> {
    pub(crate) fn from_ask(ask: &'a Ask<'_>) -> Self {
        Self {
            request_id: ask.ctx.id,
            app_id: ask.app,
            principal_id: ask.principal,
            api_key_id: ask.api_key_id,
        }
    }
}

/// Mutable request parts inspected together under one shared guardrail byte budget.
pub(crate) struct GuardInput<'a> {
    pub system: &'a mut Option<String>,
    pub system_segments: &'a mut [String],
    pub messages: &'a mut [Message],
    pub tools: &'a mut [ToolDefinition],
    pub response_format: Option<&'a mut ResponseFormat>,
}

/// Deferred non-blocking guardrail hits recorded only once an idempotent caller wins reservation.
pub(crate) struct PendingInputHits {
    policies: Arc<[PolicySpec]>,
    pub output_policies: Arc<[PolicySpec]>,
    hits: Vec<RuleHit>,
}

impl PendingInputHits {
    pub(crate) async fn record(
        self,
        db: &PgPool,
        metrics: &ProcessMetrics,
        caller: GuardCaller<'_>,
    ) -> ApiResult<()> {
        if self.hits.is_empty() {
            return Ok(());
        }
        record_hits_and_enforce_locks(
            db,
            metrics,
            HitContext {
                request_id: caller.request_id,
                app_id: caller.app_id,
                principal_id: caller.principal_id,
                api_key_id: caller.api_key_id,
                stage: EvalStage::Input,
            },
            &self.policies,
            &self.hits,
        )
        .await
    }

    /// Persist deferred hits inside an open reservation transaction so admission and hit/lock rows
    /// commit or roll back together atomically.
    pub(crate) async fn record_in(
        &self,
        tx: &mut sqlx::PgConnection,
        request_id: Uuid,
        app_id: &str,
        principal_id: Uuid,
        api_key_id: Option<Uuid>,
    ) -> ApiResult<()> {
        if self.hits.is_empty() {
            return Ok(());
        }
        record_hits_and_enforce_locks_in(
            tx,
            HitContext {
                request_id,
                app_id,
                principal_id,
                api_key_id,
                stage: EvalStage::Input,
            },
            &self.policies,
            &self.hits,
        )
        .await
    }

    pub(crate) fn record_metrics(&self, metrics: &ProcessMetrics) {
        record_hit_metrics(metrics, EvalStage::Input, &self.hits);
    }
}

/// Check an `Idempotency-Key` BEFORE guardrails and verify admission on replay before returning
/// the duplicate response.
pub(crate) async fn check_duplicate_admitted(
    db: &PgPool,
    metrics: &ProcessMetrics,
    ask: &Ask<'_>,
    key: &IdemKey,
    expected_hash: &str,
) -> ApiResult<Option<Response>> {
    let existing = {
        let mut conn = db.acquire().await?;
        accounting::lookup_duplicate(&mut conn, ask.app, ask.principal, key, expected_hash).await?
    };
    let Some((orig_id, billing_state)) = existing else {
        return Ok(None);
    };
    requests::admit(db, metrics, ask).await?;
    Ok(Some(
        paid::duplicate(db, metrics, ask.ctx.id, orig_id, &billing_state).await,
    ))
}

/// Check lockouts before using cached policies. Locks outlive policy edits.
async fn prepare_locked(
    db: &PgPool,
    metrics: &ProcessMetrics,
    cache: &PolicyCache,
    caller: GuardCaller<'_>,
    recheck: Option<(&Ask<'_>, &IdemKey, &str)>,
    eval: impl FnOnce(&[PolicySpec]) -> (Vec<RuleHit>, Option<String>),
) -> ApiResult<Result<PendingInputHits, Response>> {
    let generation = match check_lock_and_generation(db, caller.principal_id, caller.app_id).await {
        Ok(generation) => generation,
        Err(e) if e.code == Code::Forbidden && e.field.as_deref() == Some("guardrail_lock") => {
            if let Some((ask, key, expected_hash)) = recheck
                && let Some(dup) = check_duplicate_admitted(db, metrics, ask, key, expected_hash).await?
            {
                return Ok(Err(dup));
            }
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    let AppPolicies { input, output } = cache.for_app_at(db, caller.app_id, generation).await?;
    let (hits, blocked_msg) = if input.is_empty() {
        (Vec::new(), None)
    } else {
        eval(&input)
    };
    let pending = PendingInputHits {
        policies: input,
        output_policies: output,
        hits,
    };
    if let Some(reason) = blocked_msg {
        pending.record(db, metrics, caller).await?;
        return Err(ApiError::validation(reason).field("guardrail"));
    }
    Ok(Ok(pending))
}

pub(crate) async fn prepare_or_recheck_texts_cached(
    db: &PgPool,
    metrics: &ProcessMetrics,
    cache: &PolicyCache,
    ask: &Ask<'_>,
    idem: Option<(&IdemKey, &str)>,
    texts: &mut [String],
) -> ApiResult<Result<PendingInputHits, Response>> {
    prepare_locked(
        db,
        metrics,
        cache,
        GuardCaller::from_ask(ask),
        idem.map(|(k, h)| (ask, k, h)),
        |policies| evaluate_texts_in_memory(policies, texts, MAX_EVAL_BYTES),
    )
    .await
}

pub(crate) async fn prepare_input(
    state: &State,
    caller: GuardCaller<'_>,
    input: GuardInput<'_>,
) -> ApiResult<PendingInputHits> {
    match prepare_locked(
        &state.kernel.db,
        &state.metrics,
        &state.guardrail_cache,
        caller,
        None,
        |policies| {
            evaluate_input_parts(
                policies,
                input.system,
                input.system_segments,
                input.messages,
                input.tools,
                input.response_format,
                MAX_EVAL_BYTES,
            )
        },
    )
    .await?
    {
        Ok(pending) => Ok(pending),
        Err(unexpected_dup) => {
            let _ = unexpected_dup;
            Err(ApiError::new(Code::Unavailable))
        }
    }
}

pub(crate) async fn prepare_or_recheck_parts(
    db: &PgPool,
    metrics: &ProcessMetrics,
    cache: &PolicyCache,
    ask: &Ask<'_>,
    idem: Option<(&IdemKey, &str)>,
    input: GuardInput<'_>,
) -> ApiResult<Result<PendingInputHits, Response>> {
    prepare_locked(
        db,
        metrics,
        cache,
        GuardCaller::from_ask(ask),
        idem.map(|(k, h)| (ask, k, h)),
        |policies| {
            evaluate_input_parts(
                policies,
                input.system,
                input.system_segments,
                input.messages,
                input.tools,
                input.response_format,
                MAX_EVAL_BYTES,
            )
        },
    )
    .await
}
