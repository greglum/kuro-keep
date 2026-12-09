//! `tools/call` of an approved upstream tool (`upstream__<upstream_id>__<tool_name>`), through
//! three gates:
//! 1. The `mcp.call` scope, then the one authorization and pinning statement (`upstream_tools`),
//!    the arguments against the pinned schema (refused whole if it cannot be checked), and input
//!    guardrails (lock, block or redact). Their hits are kept before anything else can refuse, and
//!    redacted arguments are checked against the schema again.
//! 2. A bounded place among concurrent upstream calls and a committed, metadata-only
//!    `mcp_upstream.call_attempt` audit event (an attempt that cannot be audited is not made).
//!    Then the stored registration is validated again, the upstream's own credential read (never
//!    the caller's key), and the authorization, the pin and the registration checked once more.
//!    When sync last saw the upstream speak `2026-07-28`, `tools/call` is then sent as one modern
//!    request with no handshake. Only a `400` version refusal to that very request, naming
//!    `2026-07-28` and listing a legacy revision, sent as one JSON object (never an event
//!    stream) with no repeated key, leads to a fallback. The checks run again before each legacy request: `initialize`,
//!    `notifications/initialized` and `tools/call`. A grant, key,
//!    principal or approval revoked, or an upstream turned off or changed, while the upstream
//!    answered stops the call before anything more is sent. Any other answer to a modern call
//!    may mean the tool ran, so it is never sent again, and the proxy never writes the hint.
//! 3. A well-formed result with text-only content, output guardrails over the whole result
//!    (`upstream_result`), and a metadata-only record: a `resource_requests` row, an
//!    `execute_tool` span, process metrics and the `mcp_upstream_tool.call` audit event, with ids,
//!    the definition hash, the outcome and the duration, never arguments or results.
//!
//! An unknown name, a missing scope and a tool the key may not call all answer the same
//! "Unknown MCP tool.", so names cannot be probed. Upstream error text is never passed on.

use std::{sync::Arc, time::Duration};

use kernel::{
    ApiError, Code,
    api_key::ApiKeyAuth,
    audit::{self, Event},
    authz::Operation,
    context::RequestCtx,
};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use tokio::time::Instant;

use super::{
    schema_check,
    tools::{RpcErr, api_err_to_tool_or_rpc},
    upstream_result::{guard_output, tool_error, upstream_failed},
    upstream_tools::{self, Pinned},
};
use crate::{
    guardrails::prepared::{GuardCaller, GuardInput, prepare_input},
    mcp::MODERN_VERSION,
    mcp_discovery::{
        Failure,
        client::{ModernCall, Upstream},
    },
    mcp_upstreams::{COLUMNS, Row, Settings},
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
        upstream_tools::resolve(&mut conn, key, name, None)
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
    let caller = GuardCaller {
        request_id: request,
        app_id: app,
        principal_id: principal,
        api_key_id: Some(key.id),
    };
    let pending = match prepare_input(
        state,
        caller,
        GuardInput {
            system: &mut None,
            system_segments: &mut [],
            messages: &mut messages,
            tools: &mut [],
            response_format: None,
        },
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return api_err_to_tool_or_rpc(refuse(e).await),
    };
    let output_policies = Arc::clone(&pending.output_policies);
    // The hits count toward a lock even when the redacted arguments are refused below.
    if let Err(e) = pending.record(db, &state.metrics, caller).await {
        return api_err_to_tool_or_rpc(refuse(e).await);
    }
    let sent = args.to_string();
    let redacted = messages[0].tool_calls[0].arguments.as_str();
    if redacted != sent {
        let fits = serde_json::from_str(redacted)
            .ok()
            .filter(|v| schema_check::check(&pinned.input_schema.0, v).is_ok());
        let Some(v) = fits else {
            let e =
                ApiError::validation("Redacted arguments no longer fit the tool schema.").field("guardrail");
            return api_err_to_tool_or_rpc(refuse(e).await);
        };
        args = v;
    }

    // Gate 2: a place, the attempt on record, then the exchange.
    let Ok(_permit) = state.mcp_upstream_calls.clone().try_acquire_owned() else {
        refuse(ApiError::new(Code::Overloaded)).await;
        return Ok(tool_error(
            "overloaded",
            "Too many upstream tool calls are running; retry.",
        ));
    };
    let target = format!("{}/{}", pinned.upstream_id, pinned.tool_name);
    let attempt = json!({
        "upstream_id": pinned.upstream_id,
        "tool_name": pinned.tool_name,
        "definition_sha256": pinned.definition_sha256,
        "app_id": app,
        "api_key_id": key.id,
    });
    let ev = Event::success(
        principal,
        ctx.id,
        "mcp_upstream.call_attempt",
        (TARGET, &target),
        attempt,
    );
    if let Err(e) = audit::record(db, ev).await {
        return api_err_to_tool_or_rpc(refuse(e.into()).await);
    }
    if let Err(e) = start(state, &ask).await {
        return api_err_to_tool_or_rpc(refuse(e).await);
    }
    let row = OpenRow::new(state, ctx.id);
    let started = Instant::now();
    let (outcome, answer) = match exchange(state, key, name, &pinned, args).await {
        Ok(result) => guard_output(state, ctx, key, &output_policies, result).await,
        Err(reason) => ("upstream_failed", Ok(upstream_failed(reason))),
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

/// Validate the stored registration and read its credential; then, only while the key may still
/// call the same pinned definition on the same registration, `tools/call`: modern when the
/// stored hint says so, else after the legacy handshake. The checks run again before each legacy
/// request (a fallback `initialize`, `notifications/initialized` and `tools/call`), so a revoke
/// committed while an answer was awaited sends nothing more.
/// One deadline and the client's one byte limit cover it all. A fixed reason on failure, never
/// upstream text.
async fn exchange(
    state: &State,
    key: &ApiKeyAuth,
    name: &str,
    pinned: &Pinned,
    args: Value,
) -> Result<Value, &'static str> {
    let limit = Duration::from_secs(state.kernel.config.limits.model_timeout_secs.min(MAX_SECS));
    let deadline = Instant::now() + limit;
    let dir = &state.kernel.config.connection_secrets_dir;
    let run = async {
        let stored = registration(state, pinned).await?;
        let settings = stored.row.settings();
        settings.validate(dir).await.map_err(|_| "registration")?;
        let mut upstream = Upstream::new(&settings, dir, limit)
            .await
            .map_err(|_| "credential")?;
        let check = || still_allowed(state, key, name, pinned, &settings);
        check().await?;
        let mut offer = None;
        if stored.negotiated_protocol_version.as_deref() == Some(MODERN_VERSION) {
            match upstream
                .call_tool_modern(&pinned.tool_name, args.clone())
                .await
                .map_err(reason)?
            {
                ModernCall::Answered(result) => return Ok(result),
                ModernCall::Legacy(revision) => {
                    check().await?;
                    offer = Some(revision);
                }
            }
        }
        upstream.initialize(offer).await.map_err(reason)?;
        check().await?;
        upstream.initialized().await.map_err(reason)?;
        check().await?;
        upstream.call_tool(&pinned.tool_name, args).await.map_err(reason)
    };
    tokio::time::timeout_at(deadline, run)
        .await
        .unwrap_or(Err("timeout"))
}

/// The upstream row with the revision hint the last sync saved. The hint selects the wire
/// format only; it is not part of [`Pinned`] or of any check.
#[derive(sqlx::FromRow)]
struct Stored {
    #[sqlx(flatten)]
    row: Row,
    negotiated_protocol_version: Option<String>,
}

/// The upstream row as stored now, if it is still the one the tool was pinned under.
async fn registration(state: &State, pinned: &Pinned) -> Result<Stored, &'static str> {
    let mut conn = state.kernel.db.acquire().await.map_err(|_| "unavailable")?;
    load(&mut conn, pinned).await
}

async fn load(conn: &mut PgConnection, pinned: &Pinned) -> Result<Stored, &'static str> {
    let sql = format!("SELECT {COLUMNS}, negotiated_protocol_version FROM mcp_upstreams WHERE id = $1");
    let stored: Stored = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&pinned.upstream_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| "unavailable")?
        .ok_or("changed")?;
    match stored.row.updated_at == pinned.upstream_updated_at {
        true => Ok(stored),
        false => Err("changed"),
    }
}

/// The key, its principal, its app access and grants, the upstream being on, and the approval
/// all still hold for exactly `pinned`, and the registration still has `settings`.
async fn still_allowed(
    state: &State,
    key: &ApiKeyAuth,
    name: &str,
    pinned: &Pinned,
    settings: &Settings,
) -> Result<(), &'static str> {
    let mut conn = state.kernel.db.acquire().await.map_err(|_| "unavailable")?;
    let now = upstream_tools::resolve(&mut conn, key, name, Some(settings))
        .await
        .map_err(|_| "unavailable")?;
    if now.as_ref() != Some(pinned) {
        return Err("changed");
    }
    Ok(())
}

fn reason(f: Failure) -> &'static str {
    match f {
        Failure::Timeout => "timeout",
        Failure::CredentialEcho => "credential_echo",
        Failure::RpcError => "rpc_error",
        Failure::NotConnected => "not_connected",
        // Only a modern call gives these: a result not marked complete, or a refused request.
        Failure::Incomplete => "incomplete",
        Failure::Negotiation => "negotiation",
        _ => "protocol",
    }
}
