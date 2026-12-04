//! `tools/call` of an approved upstream tool (`upstream__<upstream_id>__<tool_name>`), through
//! three gates:
//! 1. The `mcp.call` scope, then the one authorization and pinning statement (`upstream_tools`),
//!    the arguments against the pinned schema, and input guardrails (lock, block or redact). The
//!    redacted arguments are checked against the schema again.
//! 2. A bounded place among concurrent upstream calls, the stored registration validated again,
//!    the upstream's own credential read (never the caller's key), the authorization and pin
//!    checked again, then `initialize` and `tools/call` over the pinned client.
//! 3. Text-only content, output guardrails over the whole result, and a metadata-only record: a
//!    `resource_requests` row, an `execute_tool` span, process metrics and an audit event, with
//!    ids, the definition hash, the outcome and the duration, never arguments or results.
//!
//! An unknown name, a missing scope and a tool the key may not call all answer the same
//! "Unknown MCP tool.", so names cannot be probed. Upstream error text is never passed on.

use std::time::Duration;

use kernel::{
    ApiError, Code,
    api_key::ApiKeyAuth,
    audit::{self, Event},
    authz::Operation,
    context::RequestCtx,
};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::{
    schema_check,
    tools::{RpcErr, api_err_to_tool_or_rpc, tool_result},
    upstream_tools::{self, Pinned},
};
use crate::{
    guardrails::{
        engine::EvalStage,
        prepared::prepare_input_with_format,
        runtime::{evaluate_output_parts_with_policies, load_policies},
    },
    mcp_discovery::{Failure, client::Upstream},
    mcp_upstreams::{COLUMNS, Row},
    model::{Message, Role, ToolCall},
    requests::{self, Ask, OpenRow},
    state::State,
};

/// Upstream tool calls running at once in this process; another is refused, not queued.
pub(crate) const MAX_CONCURRENT: usize = 8;
/// Longest exchange with the upstream; `model_timeout_secs` also caps it.
const MAX_SECS: u64 = 30;
const TARGET: &str = "mcp_upstream_tool";

fn unknown() -> RpcErr {
    RpcErr::invalid_params("Unknown MCP tool.")
}

fn db_down(e: impl std::fmt::Display) -> RpcErr {
    tracing::warn!(error = %e, "MCP upstream tool lookup failed");
    RpcErr::internal("Database temporarily unavailable.")
}

/// A refusal shown to the caller as a failed tool result with a fixed code.
fn tool_error(code: &str, message: &str) -> Value {
    tool_result(
        message.to_owned(),
        json!({ "error": { "code": code, "message": message } }),
        true,
    )
}

pub(crate) async fn call(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    name: &str,
    args: Map<String, Value>,
) -> Result<Value, RpcErr> {
    if !key.allows(Operation::McpCall) {
        return Err(unknown());
    }
    let db = &state.kernel.db;
    let pinned = {
        let mut conn = db.acquire().await.map_err(db_down)?;
        upstream_tools::resolve(&mut conn, key, name)
            .await
            .map_err(db_down)?
    }
    .ok_or_else(unknown)?;
    let label = format!("mcp:{}", pinned.upstream_id);
    let ask = Ask::for_api_key(ctx, key, &label, Operation::McpCall);
    let refuse = |e: ApiError| requests::refused(db, &state.metrics, &ask, e);

    // Gate 1: the pinned schema, then input guardrails, then the schema again.
    let mut args = Value::Object(args);
    if let Err(why) = schema_check::check(&pinned.input_schema.0, &args) {
        refuse(ApiError::validation(why.clone())).await;
        return Err(RpcErr::invalid_params(why));
    }
    let mut message = Message::text(Role::Assistant, "");
    message.tool_calls.push(ToolCall {
        id: String::new(),
        name: String::new(),
        arguments: args.to_string(),
        thought_signature: None,
    });
    let mut messages = [message];
    let (request, app, principal) = (ctx.id, key.app_id.as_str(), key.principal.id);
    let pending = match prepare_input_with_format(
        db,
        &state.metrics,
        request,
        app,
        principal,
        Some(key.id),
        &mut None,
        &mut [],
        &mut messages,
        &mut [],
        None,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return api_err_to_tool_or_rpc(refuse(e).await),
    };
    let sent = args.to_string();
    let redacted = messages[0].tool_calls[0].arguments.as_str();
    if redacted != sent {
        args = serde_json::from_str(redacted).map_err(|_| RpcErr::internal("Redaction failed."))?;
        if schema_check::check(&pinned.input_schema.0, &args).is_err() {
            let e =
                ApiError::validation("Redacted arguments no longer fit the tool schema.").field("guardrail");
            return api_err_to_tool_or_rpc(refuse(e).await);
        }
    }
    if let Err(e) = pending
        .record(db, &state.metrics, request, app, principal, Some(key.id))
        .await
    {
        return api_err_to_tool_or_rpc(refuse(e).await);
    }

    // Gate 2: a place, the registration and pin again, then the exchange.
    let Ok(_permit) = state.mcp_upstream_calls.clone().try_acquire_owned() else {
        refuse(ApiError::new(Code::Overloaded)).await;
        return Ok(tool_error(
            "overloaded",
            "Too many upstream tool calls are running; retry.",
        ));
    };
    if let Err(e) = start(state, &ask).await {
        return api_err_to_tool_or_rpc(refuse(e).await);
    }
    let row = OpenRow::new(state, ctx.id);
    let started = Instant::now();
    let (outcome, answer) = match exchange(state, key, name, &pinned, args).await {
        Ok(result) => guard_output(state, ctx, key, result).await,
        Err(reason) => (
            "upstream_failed",
            Ok(tool_error(
                "upstream_failed",
                &format!("The upstream tool call failed ({reason})."),
            )),
        ),
    };
    row.finish(outcome).await;
    let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let detail = json!({
        "upstream_id": pinned.upstream_id,
        "tool_name": pinned.tool_name,
        "definition_sha256": pinned.definition_sha256,
        "outcome": outcome,
        "duration_ms": elapsed,
    });
    let target = format!("{}/{}", pinned.upstream_id, pinned.tool_name);
    let action = "mcp_upstream_tool.call";
    match outcome {
        "ok" => {
            let ev = Event::success(principal, ctx.id, action, (TARGET, &target), detail);
            if let Err(e) = audit::record(db, ev).await {
                tracing::warn!(error = %e, action, "audit write failed");
            }
        }
        _ => audit::refused(db, principal, ctx.id, action, (TARGET, &target), detail).await,
    }
    answer
}

/// The `started` request row. `authorize` covers resources only, so this writes its own.
async fn start(state: &State, ask: &Ask<'_>) -> Result<(), ApiError> {
    sqlx::query(
        "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, operation, outcome, api_key_id)
         VALUES ($1, $2, $3, $4, $5, 'started', $6)",
    )
    .bind(ask.ctx.id)
    .bind(ask.app)
    .bind(ask.principal)
    .bind(ask.resource)
    .bind(ask.op.as_str())
    .bind(ask.api_key_id)
    .execute(&state.kernel.db)
    .await?;
    Ok(())
}

/// Validate the stored registration, read its credential, confirm the tool is still authorized
/// and pinned to the same definition on the same registration, then send. A fixed reason on
/// failure, never upstream text.
async fn exchange(
    state: &State,
    key: &ApiKeyAuth,
    name: &str,
    pinned: &Pinned,
    args: Value,
) -> Result<Value, &'static str> {
    let limit = Duration::from_secs(state.kernel.config.limits.model_timeout_secs.min(MAX_SECS));
    let deadline = Instant::now() + limit;
    let db = &state.kernel.db;
    let dir = &state.kernel.config.connection_secrets_dir;
    let sql = format!("SELECT {COLUMNS} FROM mcp_upstreams WHERE id = $1");
    let stored: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&pinned.upstream_id)
        .fetch_optional(db)
        .await
        .map_err(|_| "unavailable")?
        .ok_or("changed")?;
    let settings = stored.settings();
    settings.validate(dir).await.map_err(|_| "registration")?;
    let upstream = Upstream::new(&settings, dir, limit)
        .await
        .map_err(|_| "credential")?;
    let mut conn = db.acquire().await.map_err(|_| "unavailable")?;
    let now = upstream_tools::resolve(&mut conn, key, name)
        .await
        .map_err(|_| "unavailable")?;
    drop(conn);
    if now.as_ref() != Some(pinned) || stored.updated_at != pinned.upstream_updated_at {
        return Err("changed");
    }
    upstream
        .call_tool(deadline, &pinned.tool_name, args)
        .await
        .map_err(reason)
}

fn reason(f: Failure) -> &'static str {
    match f {
        Failure::Timeout => "timeout",
        Failure::CredentialEcho => "credential_echo",
        Failure::RpcError => "rpc_error",
        Failure::NotConnected => "not_connected",
        _ => "protocol",
    }
}

/// Keep text content only, run output guardrails over the whole result, and answer the outcome
/// to record with what the caller gets.
async fn guard_output(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    result: Value,
) -> (&'static str, Result<Value, RpcErr>) {
    let content = result["content"].as_array().cloned().unwrap_or_default();
    let text_only = content
        .iter()
        .all(|c| c["type"] == "text" && c["text"].is_string() && c.as_object().is_some_and(|o| o.len() == 2));
    let structured = &result["structuredContent"];
    if !text_only || !(structured.is_null() || structured.is_object()) {
        let msg = "The upstream answered content other than text, which is not passed on.";
        return ("unsupported_content", Ok(tool_error("unsupported_content", msg)));
    }
    let mut kept = json!({ "content": content });
    if structured.is_object() {
        kept["structuredContent"] = structured.clone();
    }
    let is_error = result["isError"].as_bool().unwrap_or(false);
    let db = &state.kernel.db;
    let policies = match load_policies(db, Some(&key.app_id), EvalStage::Output).await {
        Ok(p) => p,
        Err(e) => return ("unavailable", api_err_to_tool_or_rpc(e)),
    };
    let wrapped = [ToolCall {
        id: String::new(),
        name: String::new(),
        arguments: kept.to_string(),
        thought_signature: None,
    }];
    let checked = evaluate_output_parts_with_policies(
        db,
        &state.metrics,
        ctx.id,
        &key.app_id,
        key.principal.id,
        Some(key.id),
        &policies,
        "",
        &wrapped,
        None,
    )
    .await;
    let safe = match checked {
        // A result the guardrails rewrote into something unreadable is not passed on.
        Ok(Ok((_, calls))) => match calls.first().map(|c| serde_json::from_str::<Value>(&c.arguments)) {
            Some(Ok(v)) => v,
            _ => {
                return (
                    "content_filter",
                    Ok(tool_error("content_filter", "Blocked by guardrail policy.")),
                );
            }
        },
        Ok(Err(msg)) => return ("content_filter", Ok(tool_error("content_filter", &msg))),
        Err(e) => return ("unavailable", api_err_to_tool_or_rpc(e)),
    };
    let mut out = safe;
    out["isError"] = json!(is_error);
    (if is_error { "tool_error" } else { "ok" }, Ok(out))
}
