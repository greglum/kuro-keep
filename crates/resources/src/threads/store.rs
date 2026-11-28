//! Database queries and short serialized transactions for multi-turn thread execution:
//! branch reconstruction, turn lease acquisition/release, and atomic redacted turn commit.

use std::collections::HashMap;

use kernel::{ApiError, ApiResult, Code};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    MAX_THREAD_MESSAGES,
    guard::{lock_app_access_in, redact_for_storage, require_threads_enabled, require_threads_enabled_in},
};
use crate::{
    model::{Message, Role},
    state::{State, db_kind},
};

#[derive(sqlx::FromRow)]
struct ThreadMsgRow {
    id: Uuid,
    parent_id: Option<Uuid>,
    role: String,
    content: String,
}

pub(crate) struct PreparedBranch {
    pub system_prompt: Option<String>,
    pub effective_parent_id: Option<Uuid>,
    pub explicit_parent: bool,
    pub messages: Vec<Message>,
}

/// Reconstruct the root-to-parent branch history in strict alternating order and enforce
/// capacity, ownership, and lease pre-checks.
pub(crate) async fn load_branch(
    state: &State,
    thread_id: Uuid,
    app_id: &str,
    principal_id: Uuid,
    requested_parent: Option<Uuid>,
) -> ApiResult<PreparedBranch> {
    require_threads_enabled(state, app_id, principal_id).await?;
    let row: Option<(Option<String>, bool)> = sqlx::query_as(
        "SELECT system_prompt,
                (active_turn_id IS NOT NULL AND active_turn_expires_at > now())
           FROM threads
          WHERE id = $1 AND app_id = $2 AND principal_id = $3",
    )
    .bind(thread_id)
    .bind(app_id)
    .bind(principal_id)
    .fetch_optional(&state.kernel.db)
    .await?;
    let Some((system_prompt, busy)) = row else {
        return Err(ApiError::new(Code::NotFound));
    };
    if busy {
        return Err(
            ApiError::with_message(Code::Conflict, "another turn is already running on this thread")
                .fix("Wait for the active turn to finish before sending the next message."),
        );
    }

    let rows: Vec<ThreadMsgRow> = sqlx::query_as(
        "SELECT id, parent_id, role, content
           FROM thread_messages
          WHERE thread_id = $1
          ORDER BY seq ASC",
    )
    .bind(thread_id)
    .fetch_all(&state.kernel.db)
    .await?;

    if (rows.len() as i64) + 2 > MAX_THREAD_MESSAGES {
        return Err(ApiError::with_message(
            Code::Conflict,
            format!("thread message limit reached ({MAX_THREAD_MESSAGES} messages)"),
        )
        .fix("Start a new conversation thread."));
    }

    let by_id: HashMap<Uuid, &ThreadMsgRow> = rows.iter().map(|r| (r.id, r)).collect();
    let effective_parent_id = match requested_parent {
        Some(pid) => {
            let Some(target) = by_id.get(&pid) else {
                return Err(
                    ApiError::validation("parent_id was not found in this thread").field("/parent_id")
                );
            };
            if target.role != "assistant" {
                return Err(
                    ApiError::validation("parent_id must reference an assistant message").field("/parent_id"),
                );
            }
            Some(pid)
        }
        None => match rows.last() {
            Some(last) if last.role == "assistant" => Some(last.id),
            Some(_) => {
                return Err(ApiError::internal("thread ended on a non-assistant message"));
            }
            None => None,
        },
    };

    let mut chain = Vec::new();
    let mut cur = effective_parent_id;
    let mut steps = 0usize;
    while let Some(mid) = cur {
        steps += 1;
        if steps > MAX_THREAD_MESSAGES as usize {
            return Err(ApiError::internal("thread ancestry cycle detected"));
        }
        let msg = by_id
            .get(&mid)
            .ok_or_else(|| ApiError::internal("thread ancestry missing parent"))?;
        let role = match msg.role.as_str() {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => return Err(ApiError::internal("unexpected thread message role")),
        };
        chain.push(Message::text(role, msg.content.clone()));
        cur = msg.parent_id;
    }
    chain.reverse();

    Ok(PreparedBranch {
        system_prompt,
        effective_parent_id,
        explicit_parent: requested_parent.is_some(),
        messages: chain,
    })
}

/// Atomically acquire the thread's turn lease after paid admission and before provider dispatch.
/// Returns the app's `threads_generation` captured under `apps FOR SHARE` so mid-turn opt-out
/// followed by re-enable still cancels persistence of pre-opt-out generations.
pub(crate) async fn acquire_turn_lease(
    state: &State,
    thread_id: Uuid,
    app_id: &str,
    principal_id: Uuid,
    request_id: Uuid,
    expected_parent: Option<Uuid>,
    explicit_parent: bool,
) -> ApiResult<i64> {
    let mut tx = state.kernel.db.begin().await?;
    let generation = require_threads_enabled_in(&mut tx, app_id, principal_id).await?;
    let row: Option<(bool,)> = sqlx::query_as(
        "SELECT (active_turn_id IS NOT NULL AND active_turn_expires_at > now())
           FROM threads
          WHERE id = $1 AND app_id = $2 AND principal_id = $3
          FOR UPDATE",
    )
    .bind(thread_id)
    .bind(app_id)
    .bind(principal_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((busy,)) = row else {
        return Err(ApiError::new(Code::NotFound));
    };
    if busy {
        return Err(
            ApiError::with_message(Code::Conflict, "another turn is already running on this thread")
                .fix("Wait for the active turn to finish before sending the next message."),
        );
    }

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM thread_messages WHERE thread_id = $1")
        .bind(thread_id)
        .fetch_one(&mut *tx)
        .await?;
    if count + 2 > MAX_THREAD_MESSAGES {
        return Err(ApiError::with_message(
            Code::Conflict,
            format!("thread message limit reached ({MAX_THREAD_MESSAGES} messages)"),
        )
        .fix("Start a new conversation thread."));
    }

    if explicit_parent {
        if let Some(pid) = expected_parent {
            let ok: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM thread_messages
                     WHERE thread_id = $1 AND id = $2 AND role = 'assistant'
                )",
            )
            .bind(thread_id)
            .bind(pid)
            .fetch_one(&mut *tx)
            .await?;
            if !ok {
                return Err(
                    ApiError::validation("parent_id was not found in this thread").field("/parent_id")
                );
            }
        }
    } else {
        let latest: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM thread_messages WHERE thread_id = $1 ORDER BY seq DESC LIMIT 1",
        )
        .bind(thread_id)
        .fetch_optional(&mut *tx)
        .await?;
        if latest != expected_parent {
            return Err(
                ApiError::with_message(Code::Conflict, "thread updated while preparing this turn")
                    .fix("Reload the thread and retry."),
            );
        }
    }

    let lease_secs = state.kernel.config.limits.model_timeout_secs.saturating_add(60) as f64;
    sqlx::query(
        "UPDATE threads
            SET active_turn_id = $2,
                active_turn_expires_at = now() + make_interval(secs => $3)
          WHERE id = $1",
    )
    .bind(thread_id)
    .bind(request_id)
    .bind(lease_secs)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(generation)
}

pub(crate) async fn release_turn_lease(db: &PgPool, thread_id: Uuid, request_id: Uuid) {
    if let Err(e) = sqlx::query(
        "UPDATE threads
            SET active_turn_id = NULL, active_turn_expires_at = NULL
          WHERE id = $1 AND active_turn_id = $2",
    )
    .bind(thread_id)
    .bind(request_id)
    .execute(db)
    .await
    {
        tracing::warn!(
            thread_id = %thread_id,
            request_id = %request_id,
            kind = %db_kind(&e),
            "could not release thread turn lease"
        );
    }
}

pub(crate) struct PersistArgs {
    pub thread_id: Uuid,
    pub app_id: String,
    pub principal_id: Uuid,
    pub request_id: Uuid,
    pub resource_id: String,
    pub parent_id: Option<Uuid>,
    pub expected_generation: i64,
    pub user_content: String,
    pub assistant_content: String,
    pub finish_reason: Option<&'static str>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
}

/// Atomically persist the storage-redacted `(user, assistant)` pair and clear `active_turn_id`.
/// Returns `Ok(Some((user_msg_id, assistant_msg_id)))` when persisted, or `Ok(None)` if storage
/// redaction exceeded bounds, the thread was deleted, access was revoked, or `store_threads` was
/// disabled (even if re-enabled later) during the turn.
pub(crate) async fn commit_turn(db: &PgPool, args: PersistArgs) -> Result<Option<(Uuid, Uuid)>, sqlx::Error> {
    let safe_user = redact_for_storage(&args.user_content).ok();
    let safe_assistant = redact_for_storage(&args.assistant_content).ok();

    let mut tx = db.begin().await?;
    // Consistent lock order: apps FOR SHARE -> qualifying app-access grant FOR SHARE -> threads FOR UPDATE.
    let app_row: Option<(bool, bool, i64)> =
        sqlx::query_as("SELECT enabled, store_threads, threads_generation FROM apps WHERE id = $1 FOR SHARE")
            .bind(&args.app_id)
            .fetch_optional(&mut *tx)
            .await?;
    let app_ok = matches!(
        app_row,
        Some((true, true, consent_gen)) if consent_gen == args.expected_generation
    );
    let access_ok = if app_ok {
        lock_app_access_in(&mut tx, args.principal_id, &args.app_id).await?
    } else {
        false
    };

    let locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM threads
          WHERE id = $1 AND app_id = $2 AND principal_id = $3 AND active_turn_id = $4
          FOR UPDATE",
    )
    .bind(args.thread_id)
    .bind(&args.app_id)
    .bind(args.principal_id)
    .bind(args.request_id)
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_none() {
        return Ok(None);
    }

    let (Some(safe_user), Some(safe_assistant)) = (safe_user, safe_assistant) else {
        sqlx::query("UPDATE threads SET active_turn_id = NULL, active_turn_expires_at = NULL WHERE id = $1")
            .bind(args.thread_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(None);
    };

    if !access_ok {
        sqlx::query("UPDATE threads SET active_turn_id = NULL, active_turn_expires_at = NULL WHERE id = $1")
            .bind(args.thread_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(None);
    }

    if let Some(pid) = args.parent_id {
        let parent_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM thread_messages WHERE thread_id = $1 AND id = $2)",
        )
        .bind(args.thread_id)
        .bind(pid)
        .fetch_one(&mut *tx)
        .await?;
        if !parent_exists {
            sqlx::query(
                "UPDATE threads SET active_turn_id = NULL, active_turn_expires_at = NULL WHERE id = $1",
            )
            .bind(args.thread_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(None);
        }
    }

    let next_seq: i32 =
        sqlx::query_scalar("SELECT COALESCE(MAX(seq) + 1, 0) FROM thread_messages WHERE thread_id = $1")
            .bind(args.thread_id)
            .fetch_one(&mut *tx)
            .await?;

    let user_msg_id = Uuid::now_v7();
    let assistant_msg_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO thread_messages (id, thread_id, parent_id, seq, role, content, request_id)
         VALUES ($1, $2, $3, $4, 'user', $5, $6)",
    )
    .bind(user_msg_id)
    .bind(args.thread_id)
    .bind(args.parent_id)
    .bind(next_seq)
    .bind(&safe_user)
    .bind(args.request_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO thread_messages
            (id, thread_id, parent_id, seq, role, content, request_id, resource_id, finish_reason, input_tokens, output_tokens)
         VALUES ($1, $2, $3, $4, 'assistant', $5, $6, $7, $8, $9, $10)",
    )
    .bind(assistant_msg_id)
    .bind(args.thread_id)
    .bind(user_msg_id)
    .bind(next_seq + 1)
    .bind(&safe_assistant)
    .bind(args.request_id)
    .bind(&args.resource_id)
    .bind(args.finish_reason)
    .bind(args.input_tokens)
    .bind(args.output_tokens)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE threads
            SET active_turn_id = NULL,
                active_turn_expires_at = NULL,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(args.thread_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((user_msg_id, assistant_msg_id)))
}
