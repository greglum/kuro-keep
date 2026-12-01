//! `POST /api/v1/admin/mcp-upstreams/{id}/discover`: one operator action that asks a registered
//! upstream MCP server for its tools and answers them. Nothing is stored, enabled, granted or
//! served by `/mcp`. The row is read and validated again here, because it may have been written
//! under other rules, and the credential is read only for this exchange (`client`).
//!
//! The exchange runs in a tracked task, so its outcome is audited even when the caller has gone,
//! which stops it.
//! `mcp_upstream.discover_attempt` is committed before anything is sent: an attempt that cannot
//! be audited is not made. Audit detail holds counts and fixed reasons, never upstream text.

mod answer;
mod client;
#[cfg(test)]
mod tests;

use std::time::{Duration, Instant};

use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Code, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    error::REQUEST_ID,
    id::{invalid_id, is_valid_id},
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    mcp_upstreams::{COLUMNS, Row},
    state::State,
};

const TARGET: &str = "mcp_upstream";
const ACTION: &str = "mcp_upstream.discover";

/// Longest exchange, DNS and credential read included. `model_timeout_secs` also caps it, since
/// the config keeps that below `request_timeout_secs`.
const MAX_SECS: u64 = 10;

/// Why an exchange gave no tools. Every text here is fixed: nothing the upstream sent is in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    Credential,
    NotConnected,
    Http,
    Unreadable,
    Malformed,
    Revision,
    RpcError,
    Cursor,
    Limit,
    Tool,
    CredentialEcho,
    Timeout,
}

impl Failure {
    /// The audit `reason`.
    fn reason(self) -> &'static str {
        match self {
            Self::Credential => "credential",
            Self::NotConnected => "not_connected",
            Self::Http => "http",
            Self::Unreadable => "unreadable",
            Self::Malformed => "malformed",
            Self::Revision => "revision",
            Self::RpcError => "rpc_error",
            Self::Cursor => "cursor",
            Self::Limit => "limit",
            Self::Tool => "tool",
            Self::CredentialEcho => "credential_echo",
            Self::Timeout => "timeout",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Credential => "The upstream MCP credential could not be read.",
            Self::NotConnected => {
                "The upstream MCP server could not be reached or its address is not allowed."
            }
            Self::Http => "The upstream MCP server did not accept the request.",
            Self::Unreadable => "The upstream MCP answer failed or was too large.",
            Self::Malformed => "The upstream MCP answer was not valid.",
            Self::Revision => "The upstream MCP server offers no supported protocol revision or no tools.",
            Self::RpcError => "The upstream MCP server answered with an error.",
            Self::Cursor => "The upstream MCP server sent an invalid or repeated cursor.",
            Self::Limit => "The upstream MCP server lists too many tools or pages.",
            Self::Tool => "The upstream MCP server listed a tool that is invalid or too large.",
            Self::CredentialEcho => "The upstream MCP answer contained the credential.",
            Self::Timeout => "The upstream MCP server took too long.",
        }
    }
}

impl From<Failure> for ApiError {
    fn from(f: Failure) -> Self {
        let code = match f {
            Failure::Credential => Code::Unavailable,
            _ => Code::UpstreamFailed,
        };
        ApiError::with_message(code, f.message())
    }
}

#[utoipa::path(post, path = "/api/v1/admin/mcp-upstreams/{id}/discover", tag = "mcp-upstreams", params(("id" = String, Path)), responses((status = 200, description = "The tools the upstream lists now; nothing is stored or exposed", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Upstream failure, unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn discover(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    let actor = op.principal.id;
    let call = Call {
        actor,
        request: ctx.id,
        id,
        gone: CancellationToken::new(),
    };
    let _caller = call.gone.clone().drop_guard();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let owner = state.clone();
    state.tracker.spawn(REQUEST_ID.scope(ctx.id, async move {
        let _ = tx.send(own(&owner, &call).await);
    }));
    rx.await.map_err(|_| ApiError::new(Code::Unavailable))?
}

struct Call {
    actor: Uuid,
    request: Uuid,
    id: String,
    /// Cancelled when the caller disconnects or its request times out.
    gone: CancellationToken,
}

impl Call {
    fn success<'a>(&'a self, action: &'a str, detail: Value) -> Event<'a> {
        Event::success(self.actor, self.request, action, (TARGET, &self.id), detail)
    }
}

/// Run the exchange and record its outcome.
async fn own(state: &State, call: &Call) -> ApiResult<Json<Value>> {
    let db = &state.kernel.db;
    let started = Instant::now();
    let mut detail = json!({});
    let result = run(state, call, &mut detail).await;
    detail["elapsed_ms"] = json!(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    match result {
        Ok(v) => {
            audit::record(db, call.success(ACTION, detail)).await?;
            Ok(Json(v))
        }
        Err(e) => {
            detail["code"] = json!(e.code.as_str());
            audit::refused(db, call.actor, call.request, ACTION, (TARGET, &call.id), detail).await;
            Err(e)
        }
    }
}

async fn run(state: &State, call: &Call, detail: &mut Value) -> ApiResult<Value> {
    let id = call.id.as_str();
    if state.shutdown.is_cancelled() || state.tracker.is_closed() {
        return Err(ApiError::new(Code::Unavailable));
    }
    if !is_valid_id(id) {
        return Err(invalid_id());
    }
    let db = &state.kernel.db;
    let dir = &state.kernel.config.connection_secrets_dir;
    let sql = format!("SELECT {COLUMNS} FROM mcp_upstreams WHERE id = $1");
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| ApiError::new(Code::NotFound))?;
    let settings = row.settings();
    settings.validate(dir).await.map_err(|mut e| {
        detail["reason"] = json!("registration");
        // The request has no body, so there is no field to point at.
        e.field = None;
        e.fix("Correct the upstream registration, then discover again.")
    })?;
    let attempt = json!({
        "endpoint_url": settings.endpoint_url,
        "allow_private_network": settings.allow_private_network,
    });
    audit::record(db, call.success("mcp_upstream.discover_attempt", attempt)).await?;
    let limit = Duration::from_secs(state.kernel.config.limits.model_timeout_secs.min(MAX_SECS));
    let found = tokio::select! {
        found = client::discover(&settings, dir, limit) => found,
        () = state.shutdown.cancelled() => return Err(stopped(detail, "shutdown")),
        () = call.gone.cancelled() => return Err(stopped(detail, "caller_gone")),
    };
    let found = found.inspect_err(|f| detail["reason"] = json!(f.reason()))?;
    detail["pages"] = json!(found.pages);
    detail["tools"] = json!(found.tools.len());
    Ok(json!({
        "id": id,
        "protocol_version": found.revision,
        "pages": found.pages,
        "tools": found.tools,
    }))
}

fn stopped(detail: &mut Value, reason: &'static str) -> ApiError {
    detail["reason"] = json!(reason);
    ApiError::new(Code::Unavailable)
}
