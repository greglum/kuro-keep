//! Mandatory PII/secret storage redaction, dispatch-time chain revalidation, persistence,
//! retrieval, and self-erasure for `/v1/responses`.

use std::ops::Range;

use kernel::{ApiError, ApiResult, Code};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{chain::MAX_CHAIN_DEPTH, parse::bad, wire::ResponseMeta};
use crate::{
    model::Message,
    state::State,
    threads::guard::{
        lock_app_access_in, redact_for_storage, redact_json_for_storage, redact_json_with_nested_for_storage,
        threads_disabled_error,
    },
};

#[derive(Clone)]
pub(crate) struct ResponseChainGuard {
    pub app_id: String,
    pub principal_id: Uuid,
    pub expected_generation: i64,
    pub ancestor_ids: Vec<Uuid>,
    /// Message ranges loaded from each stored response and the resource that produced it.
    pub signature_origins: Vec<(Range<usize>, String)>,
}

impl ResponseChainGuard {
    /// Drop thought signatures that another resource's stored response carried.
    pub(crate) fn strip_foreign_signatures(&self, target: &str, messages: &mut [Message]) {
        for (range, _) in self.signature_origins.iter().filter(|(_, r)| r != target) {
            for msg in messages.get_mut(range.clone()).into_iter().flatten() {
                for tc in &mut msg.tool_calls {
                    tc.thought_signature = None;
                }
            }
        }
    }
}

/// Revalidate opt-in consent, app access, generation, and full ancestor existence inside a
/// short serialized transaction at dispatch time after queueing.
pub(crate) async fn revalidate_chain_at_dispatch(
    db: &PgPool,
    guard: &ResponseChainGuard,
) -> Result<(), Code> {
    let mut tx = db.begin().await.map_err(|_| Code::Unavailable)?;
    let app_row: Option<(bool, bool, i64)> =
        sqlx::query_as("SELECT enabled, store_threads, threads_generation FROM apps WHERE id = $1 FOR SHARE")
            .bind(&guard.app_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Code::Unavailable)?;
    let Some((true, store_threads, generation)) = app_row else {
        return Err(Code::Forbidden);
    };
    let has_access = lock_app_access_in(&mut tx, guard.principal_id, &guard.app_id)
        .await
        .map_err(|_| Code::Unavailable)?;
    if !has_access || !store_threads || generation != guard.expected_generation {
        return Err(Code::Forbidden);
    }
    if !guard.ancestor_ids.is_empty() {
        let mut ids = guard.ancestor_ids.clone();
        ids.sort_unstable();
        ids.dedup();
        let locked: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM responses
              WHERE app_id = $1 AND principal_id = $2 AND threads_generation = $3 AND id = ANY($4)
              ORDER BY id
                FOR KEY SHARE",
        )
        .bind(&guard.app_id)
        .bind(guard.principal_id)
        .bind(generation)
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(|_| Code::Unavailable)?;
        if locked.len() != ids.len() {
            return Err(Code::NotFound);
        }
    }
    tx.commit().await.map_err(|_| Code::Unavailable)?;
    Ok(())
}

fn ensure_immutable_fields(orig: &Value, safe: &Value, keys: &[&str], what: &str) -> ApiResult<()> {
    for k in keys {
        if orig.get(*k) != safe.get(*k) {
            return Err(
                ApiError::validation(format!("{what} matched mandatory PII/secret redaction."))
                    .field("guardrail"),
            );
        }
    }
    Ok(())
}

pub(super) async fn commit_response(
    db: &PgPool,
    meta: ResponseMeta,
    status: &'static str,
    finish_reason: Option<&str>,
    output_items: Value,
    usage: Value,
    incomplete_details: Option<Value>,
) -> ApiResult<()> {
    let safe_inst = meta.instructions.as_deref().map(redact_for_storage).transpose()?;
    let safe_in = redact_json_with_nested_for_storage(&meta.input_items)?;
    let safe_out = redact_json_with_nested_for_storage(&output_items)?;
    for (original, safe) in [(&meta.input_items, &safe_in), (&output_items, &safe_out)] {
        if let (Some(original), Some(safe)) = (original.as_array(), safe.as_array()) {
            for (item, safe_item) in original.iter().zip(safe) {
                ensure_immutable_fields(
                    item,
                    safe_item,
                    &["id", "call_id", "name", "extra_content"],
                    "Stored response item",
                )?;
            }
        }
    }
    let safe_tools = redact_json_for_storage(&meta.tools)?;
    if let (Some(orig_arr), Some(safe_arr)) = (meta.tools.as_array(), safe_tools.as_array()) {
        for (o, s) in orig_arr.iter().zip(safe_arr.iter()) {
            ensure_immutable_fields(o, s, &["name", "parameters"], "Stored tool definition")?;
        }
    }
    let safe_choice = meta
        .tool_choice
        .as_ref()
        .map(|tc| {
            let safe = redact_json_for_storage(tc)?;
            if safe != *tc {
                return Err(ApiError::validation(
                    "Stored tool_choice matched mandatory PII/secret redaction.",
                )
                .field("guardrail"));
            }
            Ok(safe)
        })
        .transpose()?;
    let safe_fmt = meta
        .text_format
        .as_ref()
        .map(|fmt| {
            let safe = redact_json_for_storage(fmt)?;
            ensure_immutable_fields(fmt, &safe, &["name", "schema"], "Stored response format")?;
            Ok::<_, ApiError>(safe)
        })
        .transpose()?;
    let safe_reason = meta.reasoning.as_ref().map(redact_json_for_storage).transpose()?;
    let safe_meta = redact_json_for_storage(&meta.metadata)?;

    let mut tx = db.begin().await?;
    let app_row: Option<(bool, bool, i64)> =
        sqlx::query_as("SELECT enabled, store_threads, threads_generation FROM apps WHERE id = $1 FOR SHARE")
            .bind(&meta.app_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((true, store_threads, generation)) = app_row else {
        return Err(ApiError::new(Code::Forbidden));
    };
    if !lock_app_access_in(&mut tx, meta.principal_id, &meta.app_id).await? {
        return Err(ApiError::new(Code::Forbidden));
    }
    if !store_threads || generation != meta.expected_generation {
        return Err(threads_disabled_error());
    }
    let chain_depth = if let Some(prev_id) = meta.previous_response_id {
        let depth: Option<i32> = sqlx::query_scalar(
            "SELECT chain_depth FROM responses
              WHERE id = $1 AND app_id = $2 AND principal_id = $3 AND threads_generation = $4
                FOR KEY SHARE",
        )
        .bind(prev_id)
        .bind(&meta.app_id)
        .bind(meta.principal_id)
        .bind(generation)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(d) = depth else {
            return Err(ApiError::with_message(
                Code::NotFound,
                "Previous response not found.",
            ));
        };
        if d + 1 > MAX_CHAIN_DEPTH {
            return Err(bad(
                "Response chain depth cannot exceed 64.",
                "previous_response_id",
            ));
        }
        d + 1
    } else {
        meta.chain_depth
    };

    sqlx::query(
        "INSERT INTO responses (
            id, app_id, principal_id, api_key_id, request_id, previous_response_id,
            chain_depth, threads_generation, status, model, resource_id, finish_reason,
            instructions, input_items, output_items, tools, tool_choice, parallel_tool_calls,
            max_output_tokens, text_format, reasoning, metadata, usage, incomplete_details, created_at
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,$25)",
    )
    .bind(meta.response_id)
    .bind(&meta.app_id)
    .bind(meta.principal_id)
    .bind(meta.api_key_id)
    .bind(meta.request_id)
    .bind(meta.previous_response_id)
    .bind(chain_depth)
    .bind(generation)
    .bind(status)
    .bind(&meta.public_model)
    .bind(&meta.target_model)
    .bind(finish_reason)
    .bind(safe_inst.as_deref())
    .bind(safe_in)
    .bind(safe_out)
    .bind(safe_tools)
    .bind(safe_choice)
    .bind(meta.parallel_tool_calls)
    .bind(meta.max_output_tokens)
    .bind(safe_fmt)
    .bind(safe_reason)
    .bind(safe_meta)
    .bind(usage)
    .bind(incomplete_details)
    .bind(meta.created_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn get_response(
    state: &State,
    app_id: &str,
    principal_id: Uuid,
    id: Uuid,
) -> ApiResult<Value> {
    let row: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                    'id', 'resp_' || replace(r.id::text, '-', ''),
                    'object', 'response',
                    'created_at', floor(extract(epoch FROM r.created_at))::bigint,
                    'status', r.status,
                    'model', r.model,
                    'previous_response_id', CASE WHEN r.previous_response_id IS NULL THEN NULL
                        ELSE 'resp_' || replace(r.previous_response_id::text, '-', '') END,
                    'instructions', r.instructions,
                    'output', r.output_items,
                    'parallel_tool_calls', COALESCE(r.parallel_tool_calls, true),
                    'tools', r.tools,
                    'tool_choice', COALESCE(r.tool_choice, '\"auto\"'::jsonb),
                    'text', jsonb_build_object('format', COALESCE(r.text_format, '{\"type\":\"text\"}'::jsonb)),
                    'reasoning', r.reasoning,
                    'max_output_tokens', r.max_output_tokens,
                    'metadata', r.metadata,
                    'usage', r.usage,
                    'incomplete_details', r.incomplete_details,
                    'error', r.error
                )
           FROM responses r JOIN apps a ON a.id = r.app_id
          WHERE r.id = $1 AND r.app_id = $2 AND r.principal_id = $3
            AND a.enabled AND a.store_threads AND r.threads_generation = a.threads_generation",
    )
    .bind(id)
    .bind(app_id)
    .bind(principal_id)
    .fetch_optional(&state.kernel.db)
    .await?;
    row.ok_or_else(|| ApiError::with_message(Code::NotFound, "Response not found."))
}

pub(super) async fn delete_response(
    state: &State,
    app_id: &str,
    principal_id: Uuid,
    id: Uuid,
) -> ApiResult<bool> {
    let done = sqlx::query("DELETE FROM responses WHERE id = $1 AND app_id = $2 AND principal_id = $3")
        .bind(id)
        .bind(app_id)
        .bind(principal_id)
        .execute(&state.kernel.db)
        .await?;
    Ok(done.rows_affected() > 0)
}
