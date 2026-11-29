//! `POST /_mw/api/v1/threads/{id}/turns`: HTTP admission, idempotency replay lookup,
//! guardrail evaluation, paid reservation, and handoff to the tracked turn owner.

use axum::{
    body::Bytes,
    extract::State as AxState,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, Code, PathArgs,
    authz::{Operation, authorize},
    context::{AppSession, RequestCtx},
    id::{ID_RULE, is_valid_id},
    sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{
    owner::{TurnDispatch, own_turn_lifecycle},
    store::load_branch,
};
use crate::{
    accounting::{chat_tokens, lookup_duplicate, request_hash},
    capabilities::{self, ProviderOptions},
    guardrails::{engine::EvalStage, runtime::load_policies},
    model::{Message, Role},
    paid::{self, Spec},
    requests::{self, Ask},
    state::State,
};

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TurnBody {
    pub resource: String,
    pub content: String,
    pub max_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub parent_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_options: Option<ProviderOptions>,
}

fn check_branch_chars(
    system_prompt: &Option<String>,
    messages: &[Message],
    max_chars: usize,
) -> Result<(), ApiError> {
    let total_chars: usize = messages.iter().map(|m| m.content.chars().count()).sum::<usize>()
        + system_prompt.as_ref().map_or(0, |s| s.chars().count());
    if total_chars > max_chars {
        return Err(ApiError::validation("conversation history exceeds input limit")
            .field("/content")
            .fix(format!(
                "Keep system prompt, history, and message within {max_chars} characters in all."
            )));
    }
    Ok(())
}

async fn preflight_turn(
    state: &State,
    app_id: &str,
    principal_id: Uuid,
    resource: &str,
    thread_id: Uuid,
    key: &crate::accounting::IdemKey,
    expected_hash: &str,
) -> Result<Option<(Uuid, String)>, ApiError> {
    let mut conn = state.kernel.db.acquire().await?;
    authorize(
        &mut conn,
        principal_id,
        app_id,
        resource,
        Operation::ModelGenerate,
    )
    .await?;
    let owns_thread: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM threads WHERE id = $1 AND app_id = $2 AND principal_id = $3)",
    )
    .bind(thread_id)
    .bind(app_id)
    .bind(principal_id)
    .fetch_one(&mut *conn)
    .await?;
    if !owns_thread {
        return Err(ApiError::new(Code::NotFound));
    }
    lookup_duplicate(&mut conn, app_id, principal_id, key, expected_hash).await
}

async fn recheck_duplicate(
    state: &State,
    app_id: &str,
    principal_id: Uuid,
    key: &crate::accounting::IdemKey,
    expected_hash: &str,
) -> Result<Option<(Uuid, String)>, ApiError> {
    let mut conn = state.kernel.db.acquire().await?;
    lookup_duplicate(&mut conn, app_id, principal_id, key, expected_hash).await
}

#[utoipa::path(post, path = "/_mw/api/v1/threads/{id}/turns", tag = "threads", params(("id" = String, Path), ("Idempotency-Key" = String, Header, description = "v1.<unix_seconds>.<16-128 URL-safe characters>")), request_body = TurnBody, responses((status = 200, description = "Server-sent events: start, delta*, usage, then done (with user_message_id and assistant_message_id when persisted) or error", content_type = "text/event-stream", body = String), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn turn(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(thread_id): PathArgs<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let parsed: TurnBody = match crate::body::parse(&body, "thread turn") {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if !is_valid_id(&parsed.resource) {
        return ApiError::validation(ID_RULE).field("/resource").into_response();
    }
    if parsed.content.trim().is_empty() {
        return ApiError::validation("content must not be empty")
            .field("/content")
            .into_response();
    }
    let limits = &state.kernel.config.limits;
    if parsed.max_tokens == 0 || parsed.max_tokens > limits.model_max_output_tokens {
        return ApiError::validation("max_tokens is outside the allowed range")
            .field("/max_tokens")
            .fix(format!(
                "Use a max_tokens from 1 to {}.",
                limits.model_max_output_tokens
            ))
            .into_response();
    }

    let turn_trace = ctx.trace.child();
    let turn_start_unix_nano = crate::telemetry::Telemetry::now_unix_nano();
    let turn_ctx = RequestCtx {
        trace: turn_trace,
        ..ctx.clone()
    };
    let ask = Ask {
        ctx: &turn_ctx,
        app: &app.app_id,
        principal: app.session.principal.id,
        resource: &parsed.resource,
        op: Operation::ModelGenerate,
        api_key_id: None,
        key_monthly_budget_micros: None,
        key_tpm_limit: None,
    };

    let key = match paid::key(&state, &headers) {
        Ok(k) => k,
        Err(e) => {
            return requests::refused(&state.kernel.db, &state.metrics, &ask, e)
                .await
                .into_response();
        }
    };

    // Hash only the caller's thread ID and submitted body so retries of an omitted parent_id
    // match the original idempotency record both during generation and after persistence.
    let raw_input_hash = match serde_json::to_vec(&json!({
        "thread_id": thread_id,
        "body": &parsed,
    })) {
        Ok(v) => sha256_hex(v),
        Err(e) => {
            return requests::refused(&state.kernel.db, &state.metrics, &ask, ApiError::internal(e))
                .await
                .into_response();
        }
    };
    let scope = format!("thread:{thread_id}");
    let expected_hash = request_hash(
        &key,
        Operation::ModelGenerate.as_str(),
        &raw_input_hash,
        &scope,
        0,
    );

    // Authorize caller + resource and resolve any existing idempotency key BEFORE mutable
    // branch, capacity, or busy checks. `preflight_turn` drops its connection before any
    // refusal record acquires another connection from the pool.
    match preflight_turn(
        &state,
        &app.app_id,
        app.session.principal.id,
        &parsed.resource,
        thread_id,
        &key,
        &expected_hash,
    )
    .await
    {
        Ok(Some((orig_id, billing_state))) => {
            if let Err(e) = requests::admit(&state.kernel.db, &state.metrics, &ask).await {
                return e.into_response();
            }
            return paid::duplicate(&state.kernel.db, &state.metrics, ctx.id, orig_id, &billing_state).await;
        }
        Ok(None) => {}
        Err(e) => {
            return requests::refused(&state.kernel.db, &state.metrics, &ask, e)
                .await
                .into_response();
        }
    }

    let output_policies = match load_policies(&state.kernel.db, Some(&app.app_id), EvalStage::Output).await {
        Ok(p) => p,
        Err(e) => {
            return requests::refused(&state.kernel.db, &state.metrics, &ask, e)
                .await
                .into_response();
        }
    };

    let mut branch = match load_branch(
        &state,
        thread_id,
        &app.app_id,
        app.session.principal.id,
        parsed.parent_id,
    )
    .await
    {
        Ok(b) => b,
        Err(e) => {
            // An overlapping same-key retry can pass the first lookup just before the original
            // reservation commits, then observe the active lease or updated branch here.
            return refuse_or_duplicate(
                &state,
                ctx.id,
                &ask,
                &app.app_id,
                app.session.principal.id,
                &key,
                &expected_hash,
                e,
            )
            .await;
        }
    };

    branch
        .messages
        .push(Message::text(Role::User, parsed.content.clone()));
    if branch.messages.len() > limits.model_max_items {
        let e = ApiError::validation("too many messages in conversation branch")
            .field("/parent_id")
            .fix(format!(
                "Keep a conversation branch within {} messages, or start a new thread.",
                limits.model_max_items
            ));
        return refuse_or_duplicate(
            &state,
            ctx.id,
            &ask,
            &app.app_id,
            app.session.principal.id,
            &key,
            &expected_hash,
            e,
        )
        .await;
    }
    if let Err(e) = check_branch_chars(
        &branch.system_prompt,
        &branch.messages,
        limits.model_max_input_chars,
    ) {
        return refuse_or_duplicate(
            &state,
            ctx.id,
            &ask,
            &app.app_id,
            app.session.principal.id,
            &key,
            &expected_hash,
            e,
        )
        .await;
    }

    let pending_hits = match crate::guardrails::prepared::prepare_or_recheck_parts(
        &state.kernel.db,
        &state.metrics,
        &ask,
        Some((&key, &expected_hash)),
        &mut branch.system_prompt,
        &mut [],
        &mut branch.messages,
        &mut [],
        None,
    )
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(dup)) => return dup,
        Err(e) => {
            return refuse_or_duplicate(
                &state,
                ctx.id,
                &ask,
                &app.app_id,
                app.session.principal.id,
                &key,
                &expected_hash,
                e,
            )
            .await;
        }
    };
    // Re-check input character limits after guardrail redaction in case replacements expanded text.
    if let Err(e) = check_branch_chars(
        &branch.system_prompt,
        &branch.messages,
        limits.model_max_input_chars,
    ) {
        return refuse_or_duplicate(
            &state,
            ctx.id,
            &ask,
            &app.app_id,
            app.session.principal.id,
            &key,
            &expected_hash,
            e,
        )
        .await;
    }

    let redacted_user_content = branch
        .messages
        .last()
        .map(|m| m.content.clone())
        .unwrap_or_default();

    let spec = Spec {
        resource: &parsed.resource,
        op: Operation::ModelGenerate,
        input_hash: raw_input_hash,
        input_tokens: chat_tokens(
            branch
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .chain(branch.system_prompt.as_deref()),
        ),
        max_tokens: parsed.max_tokens,
        idempotency_scope: Some(&scope),
        failover_from: None,
        pending_hits: Some(&pending_hits),
    };
    let (options, max_tokens) = (parsed.provider_options.as_ref(), parsed.max_tokens);
    let check =
        |m: &crate::config::ModelConfig, shape| capabilities::check_generate(m, shape, options, max_tokens);
    let (paid, admitted) = match paid::admit_with_key(&state, &ask, &key, spec, check).await {
        Ok(v) => v,
        Err(e) => {
            return requests::refused(&state.kernel.db, &state.metrics, &ask, e)
                .await
                .into_response();
        }
    };
    let ticket = match paid.ticket(&state, ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return *duplicate,
    };

    // Hand the ticket to a tracked owner immediately (zero awaits between admission and spawn)
    // so client cancellation while acquiring the lease always releases the reservation cleanly.
    let (ready_tx, ready_rx) = oneshot::channel();
    state.tracker.spawn(own_turn_lifecycle(
        TurnDispatch {
            state: state.clone(),
            ticket,
            config: admitted.config,
            release: admitted.release,
            thread_id,
            app_id: app.app_id,
            principal_id: app.session.principal.id,
            resource_id: parsed.resource,
            system_prompt: branch.system_prompt,
            messages: branch.messages,
            max_tokens: parsed.max_tokens,
            provider_options: parsed.provider_options,
            effective_parent_id: branch.effective_parent_id,
            explicit_parent: branch.explicit_parent,
            redacted_user_content,
            policies: output_policies,
            turn_start_unix_nano,
        },
        ready_tx,
    ));

    let (sse_rx, disconnect_guard) = match ready_rx.await {
        Ok(Ok(ready)) => ready,
        Ok(Err(e)) => return e.into_response(),
        Err(_) => return ApiError::new(Code::Unavailable).into_response(),
    };

    // Moving `disconnect_guard` into the SSE stream ensures dropping the HTTP response cancels
    // `pre_dispatch_cancel` immediately regardless of which event the turn owner polls first.
    let sse_stream = futures::stream::unfold((sse_rx, disconnect_guard), |(mut rx, guard)| async move {
        rx.recv().await.map(|ev| (ev, (rx, guard)))
    });
    crate::sse::response(sse_stream)
}

#[allow(clippy::too_many_arguments)]
async fn refuse_or_duplicate(
    state: &State,
    ctx_id: Uuid,
    ask: &requests::Ask<'_>,
    app_id: &str,
    principal_id: Uuid,
    key: &crate::accounting::IdemKey,
    expected_hash: &str,
    fallback: ApiError,
) -> Response {
    match recheck_duplicate(state, app_id, principal_id, key, expected_hash).await {
        Ok(Some((orig_id, billing_state))) => {
            if let Err(e) = requests::admit(&state.kernel.db, &state.metrics, ask).await {
                return e.into_response();
            }
            paid::duplicate(&state.kernel.db, &state.metrics, ctx_id, orig_id, &billing_state).await
        }
        Err(conflict) => requests::refused(&state.kernel.db, &state.metrics, ask, conflict)
            .await
            .into_response(),
        Ok(None) => requests::refused(&state.kernel.db, &state.metrics, ask, fallback)
            .await
            .into_response(),
    }
}
