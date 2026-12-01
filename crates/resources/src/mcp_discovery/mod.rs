//! `POST /api/v1/admin/mcp-upstreams/{id}/discover`: one operator action that asks a registered
//! upstream MCP server for its tools and answers them. Nothing is stored, enabled, granted or
//! served by `/mcp`. The row is read and validated again here, because it may have been written
//! under other rules, and the credential is read only for this exchange (`client`).
//!
//! The exchange runs in a tracked task, which stops when the caller has gone and still audits its
//! outcome. `mcp_upstream.discover_attempt` is committed before anything is sent: an attempt that
//! cannot be audited is not made. Audit detail holds counts and fixed reasons, never upstream text.

mod answer;
mod client;
#[cfg(test)]
mod tests;

use std::time::Duration;

use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Code, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    error::REQUEST_ID,
    id::{invalid_id, is_valid_id},
};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use client::Upstream;

use crate::{
    mcp_upstreams::{COLUMNS, Row},
    state::State,
};

const TARGET: &str = "mcp_upstream";
const ACTION: &str = "mcp_upstream.discover";

/// Discoveries running at once in this process; another is refused, not queued. Each holds its
/// place until its outcome is audited.
pub(crate) const MAX_CONCURRENT: usize = 2;

/// Longest run from the first row read to the last answer. `model_timeout_secs` also caps it, since
/// the config keeps that below `request_timeout_secs`.
const MAX_SECS: u64 = 10;
/// Longest wait for the final audit write, as long as the pool waits for a connection.
const AUDIT_LIMIT: Duration = Duration::from_secs(5);

/// Why an exchange gave no tools: fixed words for the message and the audit `reason`, with
/// nothing the upstream sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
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

/// Refuse with `code`, recording why.
fn stop(detail: &mut Value, code: Code, reason: impl Serialize) -> ApiError {
    detail["reason"] = json!(reason);
    ApiError::new(code)
}

fn failed(detail: &mut Value, f: Failure) -> ApiError {
    let code = match f {
        Failure::Credential => Code::Unavailable,
        _ => Code::UpstreamFailed,
    };
    let mut e = stop(detail, code, f);
    let reason = detail["reason"].as_str().unwrap_or_default();
    e.message = Some(format!("Upstream MCP discovery failed ({reason})."));
    e
}

#[utoipa::path(post, path = "/api/v1/admin/mcp-upstreams/{id}/discover", tag = "mcp-upstreams", params(("id" = String, Path)), responses((status = 200, description = "The tools the upstream lists now; nothing is stored or exposed", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Upstream failure, unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn discover(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    let actor = op.principal.id;
    // Counted before the closed check and until the owner is, so shutdown's drain cannot pass
    // between them.
    let entering = state.tracker.token();
    if state.shutdown.is_cancelled() || state.tracker.is_closed() {
        return Err(ApiError::new(Code::Unavailable));
    }
    let slots = state.mcp_discoveries.clone();
    let permit = slots
        .try_acquire_owned()
        .map_err(|_| ApiError::new(Code::Overloaded))?;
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
        let out = own(&owner, &call).await;
        drop(permit);
        let _ = tx.send(out);
    }));
    drop(entering);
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

/// Run the exchange and record its outcome, both within a bounded time.
async fn own(state: &State, call: &Call) -> ApiResult<Json<Value>> {
    let db = &state.kernel.db;
    let started = Instant::now();
    let mut detail = json!({});
    let result = tokio::select! {
        found = run(state, call, &mut detail) => found,
        () = state.shutdown.cancelled() => Err(stop(&mut detail, Code::Unavailable, "shutdown")),
        () = call.gone.cancelled() => Err(stop(&mut detail, Code::Unavailable, "caller_gone")),
    };
    detail["elapsed_ms"] = json!(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    match result {
        Ok(v) => {
            let write = audit::record(db, call.success(ACTION, detail));
            tokio::time::timeout(AUDIT_LIMIT, write)
                .await
                .map_err(|_| ApiError::new(Code::Unavailable))??;
            Ok(Json(v))
        }
        Err(e) => {
            detail["code"] = json!(e.code.as_str());
            let target = (TARGET, call.id.as_str());
            let write = audit::refused(db, call.actor, call.request, ACTION, target, detail);
            if tokio::time::timeout(AUDIT_LIMIT, write).await.is_err() {
                tracing::warn!(action = ACTION, "audit write timed out");
            }
            Err(e)
        }
    }
}

async fn run(state: &State, call: &Call, detail: &mut Value) -> ApiResult<Value> {
    let limit = Duration::from_secs(state.kernel.config.limits.model_timeout_secs.min(MAX_SECS));
    let deadline = Instant::now() + limit;
    let prepared = tokio::time::timeout_at(deadline, prepare(state, call, limit, detail)).await;
    let upstream = prepared.unwrap_or_else(|_| Err(stop(detail, Code::Unavailable, "timeout")))?;
    let found = upstream.discover(deadline).await.map_err(|f| failed(detail, f))?;
    detail["pages"] = json!(found.pages);
    detail["tools"] = json!(found.tools.len());
    Ok(json!({
        "id": call.id,
        "protocol_version": found.revision,
        "pages": found.pages,
        "tools": found.tools,
    }))
}

/// Validate and audit the stored row, then read its credential. Sends nothing.
async fn prepare(state: &State, call: &Call, limit: Duration, detail: &mut Value) -> ApiResult<Upstream> {
    if !is_valid_id(&call.id) {
        return Err(invalid_id());
    }
    let db = &state.kernel.db;
    let dir = &state.kernel.config.connection_secrets_dir;
    let row = load(db, &call.id)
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
    let upstream = Upstream::new(&settings, dir, limit)
        .await
        .map_err(|f| failed(detail, f))?;
    // The credential may have been replaced for an endpoint saved after the audited one, so it is
    // sent only while the audited row stands. `updated_at` also catches a change made and undone.
    match load(db, &call.id).await? {
        Some(now) if now.settings() == settings && now.updated_at == row.updated_at => Ok(upstream),
        _ => Err(stop(detail, Code::Conflict, "changed")),
    }
}

async fn load(db: &PgPool, id: &str) -> Result<Option<Row>, sqlx::Error> {
    let sql = format!("SELECT {COLUMNS} FROM mcp_upstreams WHERE id = $1");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(db)
        .await
}
