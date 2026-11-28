//! Storage redaction and app-access / opt-in consent guards shared across thread CRUD and turns.

use kernel::{ApiError, ApiResult, Code};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::{
    guardrails::engine::{
        EvalStage, GuardrailAction, GuardrailRule, GuardrailStage, MAX_EVAL_BYTES, PiiKind, PolicySpec,
        evaluate_text_bounded,
    },
    state::State,
};

pub(crate) fn threads_disabled_error() -> ApiError {
    ApiError::with_message(
        Code::Forbidden,
        "conversation thread storage is disabled for this app",
    )
    .fix("Ask an operator to enable conversation threads on this app.")
}

/// Mandatory storage redaction pass applied to every persisted thread title, system prompt,
/// user message, and assistant reply, independent of optional provider guardrail policies.
pub(crate) fn redact_for_storage(text: &str) -> Result<String, ApiError> {
    let policy = PolicySpec {
        id: "storage-pii".to_owned(),
        display_name: "Storage PII Redaction".to_owned(),
        stage: GuardrailStage::Both,
        action: GuardrailAction::Redact,
        enabled: true,
        rules: vec![GuardrailRule::Pii {
            kinds: PiiKind::ALL.to_vec(),
        }],
        hit_limit: None,
    };
    let out = evaluate_text_bounded(&[policy], EvalStage::Input, text, MAX_EVAL_BYTES);
    if out.blocked {
        return Err(
            ApiError::validation("content exceeds maximum storage evaluation size")
                .fix("Shorten the message or start a new thread."),
        );
    }
    Ok(out.text)
}

/// Lock a qualifying direct or group app-access grant `FOR SHARE` inside the caller's transaction
/// so concurrent grant revocation cannot commit ahead of a persisted thread write.
/// Callers must acquire `apps FOR SHARE` first to maintain a consistent lock order.
pub(crate) async fn lock_app_access_in(
    tx: &mut Transaction<'_, Postgres>,
    principal_id: Uuid,
    app_id: &str,
) -> Result<bool, sqlx::Error> {
    let direct: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM user_app_access
          WHERE principal_id = $1 AND app_id = $2
          FOR SHARE",
    )
    .bind(principal_id)
    .bind(app_id)
    .fetch_optional(&mut **tx)
    .await?;
    if direct.is_some() {
        return Ok(true);
    }
    let via_group: Option<String> = sqlx::query_scalar(
        "SELECT ga.group_id
           FROM group_app_access ga
           JOIN group_members gm ON gm.group_id = ga.group_id
          WHERE ga.app_id = $1 AND gm.principal_id = $2
          ORDER BY ga.group_id ASC
          LIMIT 1
            FOR SHARE OF ga, gm",
    )
    .bind(app_id)
    .bind(principal_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(via_group.is_some())
}

/// Lock the app row `FOR SHARE`, lock a qualifying app-access grant `FOR SHARE`, verify the app
/// is enabled and `store_threads` is true, and return the app's current `threads_generation`.
pub(crate) async fn require_threads_enabled_in(
    tx: &mut Transaction<'_, Postgres>,
    app_id: &str,
    principal_id: Uuid,
) -> ApiResult<i64> {
    let row: Option<(bool, bool, i64)> =
        sqlx::query_as("SELECT enabled, store_threads, threads_generation FROM apps WHERE id = $1 FOR SHARE")
            .bind(app_id)
            .fetch_optional(&mut **tx)
            .await?;
    let Some((enabled, store_threads, generation)) = row else {
        return Err(ApiError::new(Code::Forbidden));
    };
    if !enabled {
        return Err(ApiError::new(Code::Forbidden));
    }
    if !lock_app_access_in(tx, principal_id, app_id).await? {
        return Err(ApiError::new(Code::Forbidden));
    }
    if !store_threads {
        return Err(threads_disabled_error());
    }
    Ok(generation)
}

/// Read-only check that the app is enabled, the principal has app access, and `store_threads`
/// is enabled.
pub(crate) async fn require_threads_enabled(
    state: &State,
    app_id: &str,
    principal_id: Uuid,
) -> ApiResult<()> {
    let mut conn = state.kernel.db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, principal_id, app_id).await? {
        return Err(ApiError::new(Code::Forbidden));
    }
    let store_threads: Option<bool> =
        sqlx::query_scalar("SELECT store_threads FROM apps WHERE id = $1 AND enabled")
            .bind(app_id)
            .fetch_optional(&mut *conn)
            .await?;
    match store_threads {
        Some(true) => Ok(()),
        Some(false) => Err(threads_disabled_error()),
        None => Err(ApiError::new(Code::Forbidden)),
    }
}
