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
        HitContext, check_lock, load_policies, record_hit_metrics, record_hits_and_enforce_locks,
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
};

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
        request_id: Uuid,
        app_id: &str,
        principal_id: Uuid,
        api_key_id: Option<Uuid>,
    ) -> ApiResult<()> {
        if self.hits.is_empty() {
            return Ok(());
        }
        record_hits_and_enforce_locks(
            db,
            metrics,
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

/// Check lockouts first (locks outlive policy edits, so this runs even with no enabled policy),
/// then load input policies from `cache`, or straight from `db` for pool-only callers.
#[allow(clippy::too_many_arguments)]
async fn prepare_locked(
    db: &PgPool,
    metrics: &ProcessMetrics,
    cache: Option<&PolicyCache>,
    request_id: Uuid,
    app_id: &str,
    principal_id: Uuid,
    api_key_id: Option<Uuid>,
    recheck: Option<(&Ask<'_>, &IdemKey, &str)>,
    eval: impl FnOnce(&[PolicySpec]) -> (Vec<RuleHit>, Option<String>),
) -> ApiResult<Result<PendingInputHits, Response>> {
    match check_lock(db, principal_id, app_id).await {
        Ok(()) => {}
        Err(e) if e.code == Code::Forbidden && e.field.as_deref() == Some("guardrail_lock") => {
            if let Some((ask, key, expected_hash)) = recheck
                && let Some(dup) = check_duplicate_admitted(db, metrics, ask, key, expected_hash).await?
            {
                return Ok(Err(dup));
            }
            return Err(e);
        }
        Err(e) => return Err(e),
    }
    let AppPolicies { input, output } = match cache {
        Some(cache) => cache.for_app(db, app_id).await?,
        None => AppPolicies {
            input: load_policies(db, Some(app_id), EvalStage::Input).await?.into(),
            output: Arc::default(),
        },
    };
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
        pending
            .record(db, metrics, request_id, app_id, principal_id, api_key_id)
            .await?;
        return Err(ApiError::validation(reason).field("guardrail"));
    }
    Ok(Ok(pending))
}

/// Pool-only form of [`prepare_or_recheck_texts_cached`]; reads input policies from `db`.
pub(crate) async fn prepare_or_recheck_texts(
    db: &PgPool,
    metrics: &ProcessMetrics,
    ask: &Ask<'_>,
    idem: Option<(&IdemKey, &str)>,
    texts: &mut [String],
) -> ApiResult<Result<PendingInputHits, Response>> {
    prepare_texts(db, metrics, None, ask, idem, texts).await
}

pub(crate) async fn prepare_or_recheck_texts_cached(
    db: &PgPool,
    metrics: &ProcessMetrics,
    cache: &PolicyCache,
    ask: &Ask<'_>,
    idem: Option<(&IdemKey, &str)>,
    texts: &mut [String],
) -> ApiResult<Result<PendingInputHits, Response>> {
    prepare_texts(db, metrics, Some(cache), ask, idem, texts).await
}

async fn prepare_texts(
    db: &PgPool,
    metrics: &ProcessMetrics,
    cache: Option<&PolicyCache>,
    ask: &Ask<'_>,
    idem: Option<(&IdemKey, &str)>,
    texts: &mut [String],
) -> ApiResult<Result<PendingInputHits, Response>> {
    prepare_locked(
        db,
        metrics,
        cache,
        ask.ctx.id,
        ask.app,
        ask.principal,
        ask.api_key_id,
        idem.map(|(k, h)| (ask, k, h)),
        |policies| evaluate_texts_in_memory(policies, texts, MAX_EVAL_BYTES),
    )
    .await
}

/// Pool-only input preparation for callers without `State` (`/mcp` model tool).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_input_with_format(
    db: &PgPool,
    metrics: &ProcessMetrics,
    request_id: Uuid,
    app_id: &str,
    principal_id: Uuid,
    api_key_id: Option<Uuid>,
    system: &mut Option<String>,
    system_segments: &mut [String],
    messages: &mut [Message],
    tools: &mut [ToolDefinition],
    response_format: Option<&mut ResponseFormat>,
) -> ApiResult<PendingInputHits> {
    prepare_input(
        db,
        metrics,
        None,
        request_id,
        app_id,
        principal_id,
        api_key_id,
        system,
        system_segments,
        messages,
        tools,
        response_format,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_input(
    db: &PgPool,
    metrics: &ProcessMetrics,
    cache: Option<&PolicyCache>,
    request_id: Uuid,
    app_id: &str,
    principal_id: Uuid,
    api_key_id: Option<Uuid>,
    system: &mut Option<String>,
    system_segments: &mut [String],
    messages: &mut [Message],
    tools: &mut [ToolDefinition],
    response_format: Option<&mut ResponseFormat>,
) -> ApiResult<PendingInputHits> {
    match prepare_locked(
        db,
        metrics,
        cache,
        request_id,
        app_id,
        principal_id,
        api_key_id,
        None,
        |policies| {
            evaluate_input_parts(
                policies,
                system,
                system_segments,
                &[],
                messages,
                tools,
                response_format,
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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_or_recheck_parts(
    db: &PgPool,
    metrics: &ProcessMetrics,
    cache: &PolicyCache,
    ask: &Ask<'_>,
    idem: Option<(&IdemKey, &str)>,
    system: &mut Option<String>,
    system_segments: &mut [String],
    system_separators: &[&'static str],
    messages: &mut [Message],
    tools: &mut [ToolDefinition],
    response_format: Option<&mut ResponseFormat>,
) -> ApiResult<Result<PendingInputHits, Response>> {
    prepare_locked(
        db,
        metrics,
        Some(cache),
        ask.ctx.id,
        ask.app,
        ask.principal,
        ask.api_key_id,
        idem.map(|(k, h)| (ask, k, h)),
        |policies| {
            evaluate_input_parts(
                policies,
                system,
                system_segments,
                system_separators,
                messages,
                tools,
                response_format,
                MAX_EVAL_BYTES,
            )
        },
    )
    .await
}
