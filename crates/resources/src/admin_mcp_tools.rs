//! Pinned upstream MCP tools (`mcp_upstream_tools`): `GET /api/v1/admin/mcp-upstreams/{id}/tools`
//! lists what the last sync stored, and `PATCH .../tools/{tool}` approves or revokes one tool. An
//! approval names the hash and registration revision the operator reviewed and holds while the
//! stored definition keeps that hash; a sync that changes it clears the approval (`store`), and so
//! does a new endpoint (`admin_mcp_upstreams`). Only a tool whose `inputSchema` can be checked in
//! full (`mcp::schema_check::validate_schema`) can be approved; the list says which can.
//! `POST .../approve-tools` approves many reviewed tools in one transaction, or none of them.

mod stored;

use std::collections::{HashMap, HashSet};

use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Body, Code, Params, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    id::{invalid_id, is_valid_id},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::{
    admin_resources::{ListQuery, refused},
    state::State,
};
use stored::{Stored, item_sql, sizes_sql, with_schema_status};

const TARGET: &str = "mcp_upstream_tool";
const BULK_ACTION: &str = "mcp_upstream_tool.bulk_approve";
/// The most tools one sync pins, so also the most one bulk approval names.
const MAX_BULK: usize = 200;
/// The longest tool name a sync stores.
const MAX_NAME: usize = 128;
const SCHEMA_FIX: &str =
    "Only a tool whose inputSchema uses the keywords listed in docs/MCP-UPSTREAMS.md can be approved.";

/// `404` unless the upstream is registered, so an empty list means "no tools synced".
pub(crate) async fn check_upstream(conn: &mut PgConnection, id: &str) -> ApiResult<()> {
    if !is_valid_id(id) {
        return Err(invalid_id());
    }
    let found: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mcp_upstreams WHERE id = $1)")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    found.then_some(()).ok_or_else(|| ApiError::new(Code::NotFound))
}

#[utoipa::path(get, path = "/api/v1/admin/mcp-upstreams/{id}/tools", tag = "mcp-upstreams", params(("id" = String, Path)), responses((status = 200, description = "Paged pinned tools with hashes, approval and drift", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    AxState(state): AxState<State>,
    _op: Operator,
    PathArgs(id): PathArgs<String>,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    let mut conn = state.kernel.db.acquire().await?;
    check_upstream(&mut conn, &id).await?;
    let limit = page_limit(q.limit);
    let sql = format!(
        "SELECT t.tool_name, NOT sz.schema_ok, NOT sz.ann_ok, {item} FROM mcp_upstream_tools t
          JOIN mcp_upstreams u ON u.id = t.upstream_id
          CROSS JOIN LATERAL {sz}
          WHERE t.upstream_id = $1 AND ($2::text IS NULL OR t.tool_name > $2)
          ORDER BY t.tool_name LIMIT $3",
        item = item_sql("sz.schema_ok", "sz.ann_ok"),
        sz = sizes_sql(),
    );
    let rows: Vec<(String, bool, bool, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&id)
        .bind(q.cursor.filter(|c| !c.contains('\0')))
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.0.clone()))
        .flatten();
    // At most one page of schemas, each within the size and depth a sync and the check allow.
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| with_schema_status(r.3, r.1, r.2))
        .collect();
    Ok(Json(json!({ "items": items, "next_cursor": next })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveBody {
    approved: bool,
    /// The `definition_sha256` the operator reviewed. Required to approve.
    expected_sha256: Option<String>,
    /// The reviewed registration's `updated_at`. Required to approve.
    expected_upstream_updated_at: Option<String>,
}

#[utoipa::path(patch, path = "/api/v1/admin/mcp-upstreams/{id}/tools/{tool}", tag = "mcp-upstreams", params(("id" = String, Path), ("tool" = String, Path, description = "The tool name, percent-encoded")), request_body = serde_json::Value, responses((status = 200, description = "The tool after the change", body = serde_json::Value), (status = 409, description = "The definition or registration changed", body = kernel::openapi::ErrorBody), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn approve(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs((id, tool)): PathArgs<(String, String)>,
    Body(b): Body<ApproveBody>,
) -> ApiResult<Json<Value>> {
    let actor = op.principal.id;
    let db = &state.kernel.db;
    let action = match b.approved {
        true => "mcp_upstream_tool.approve",
        false => "mcp_upstream_tool.revoke",
    };
    let target = format!("{id}/{tool}");
    let result = async {
        let mut tx = db.begin().await?;
        if !is_valid_id(&id) {
            return Err(invalid_id());
        }
        let revision: Option<sqlx::types::Json<String>> =
            sqlx::query_scalar("SELECT to_jsonb(updated_at) FROM mcp_upstreams WHERE id = $1 FOR SHARE")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?;
        let revision = revision.ok_or_else(|| ApiError::new(Code::NotFound))?;
        let current: Option<Stored> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM mcp_upstream_tools WHERE upstream_id = $1 AND tool_name = $2 FOR UPDATE",
            Stored::columns()
        )))
        .bind(&id)
        .bind(&tool)
        .fetch_optional(&mut *tx)
        .await?;
        let stored = current.ok_or_else(|| ApiError::new(Code::NotFound))?;
        let (hash, removed) = (&stored.definition_sha256, stored.removed_upstream);
        if b.approved {
            let Some(expected) = b.expected_sha256.as_deref() else {
                return Err(
                    ApiError::validation("approving a tool needs the expected_sha256 you reviewed")
                        .field("/expected_sha256"),
                );
            };
            if removed {
                return Err(ApiError::validation("the upstream no longer lists this tool")
                    .field("/approved")
                    .fix("Sync the upstream's tools; a removed tool cannot be approved."));
            }
            if expected != hash.as_str() {
                return Err(ApiError::with_message(
                    Code::Conflict,
                    "The tool definition changed since it was reviewed.",
                )
                .field("/expected_sha256")
                .fix("Review the current definition, then approve its definition_sha256."));
            }
            let Some(expected_revision) = b.expected_upstream_updated_at.as_deref() else {
                return Err(ApiError::validation(
                    "approving a tool needs the registration revision you reviewed",
                )
                .field("/expected_upstream_updated_at"));
            };
            if expected_revision != revision.0 {
                return Err(ApiError::with_message(
                    Code::Conflict,
                    "The upstream registration changed since it was reviewed.",
                )
                .field("/expected_upstream_updated_at")
                .fix("Reload the upstream registration and review the tool before approving it."));
            }
            if let Err(why) = stored.check() {
                return Err(
                    ApiError::validation(format!("the tool's definition cannot be checked: {why}"))
                        .field("/approved")
                        .fix(SCHEMA_FIX),
                );
            }
        }
        let sql = format!(
            "UPDATE mcp_upstream_tools t SET approved = $3,
                    approved_sha256 = CASE WHEN $3 THEN definition_sha256 ELSE approved_sha256 END,
                    approved_by = CASE WHEN $3 THEN $4 ELSE approved_by END,
                    approved_at = CASE WHEN $3 THEN now() ELSE approved_at END
              FROM mcp_upstreams u
              WHERE t.upstream_id = $1 AND u.id = t.upstream_id AND t.tool_name = $2
              RETURNING (SELECT {item} FROM {sz})",
            item = item_sql("sz.schema_ok", "sz.ann_ok"),
            sz = sizes_sql(),
        );
        let item: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(&id)
            .bind(&tool)
            .bind(b.approved)
            .bind(actor)
            .fetch_one(&mut *tx)
            .await?;
        let detail = json!({ "definition_sha256": hash });
        audit::record(
            &mut *tx,
            Event::success(actor, ctx.id, action, (TARGET, &target), detail),
        )
        .await?;
        tx.commit().await?;
        Ok(item)
    }
    .await;
    match result {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(refused(db, actor, action, (TARGET, &target), &ctx, e).await),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BulkApproveBody {
    /// The reviewed registration's `updated_at`.
    expected_upstream_updated_at: String,
    tools: Vec<ReviewedTool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedTool {
    tool_name: String,
    /// The `definition_sha256` the operator reviewed.
    expected_sha256: String,
}

/// The distinct tool names of a bulk request, or why the request as a whole is refused.
fn bulk_names(tools: &[ReviewedTool]) -> ApiResult<Vec<&str>> {
    if tools.is_empty() || tools.len() > MAX_BULK {
        return Err(ApiError::validation(format!("name 1 to {MAX_BULK} tools")).field("/tools"));
    }
    let mut seen = HashSet::new();
    for (i, t) in tools.iter().enumerate() {
        let name = t.tool_name.as_str();
        let why = if name.is_empty() || name.len() > MAX_NAME || name.contains('\0') {
            "not a tool name"
        } else if !seen.insert(name) {
            "a tool is named twice"
        } else {
            continue;
        };
        return Err(ApiError::validation(why).field(format!("/tools/{i}/tool_name")));
    }
    Ok(tools.iter().map(|t| t.tool_name.as_str()).collect())
}

#[utoipa::path(post, path = "/api/v1/admin/mcp-upstreams/{id}/approve-tools", tag = "mcp-upstreams", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "How many tools were approved: all of those named", body = serde_json::Value), (status = 409, description = "A definition or the registration changed; nothing was approved", body = kernel::openapi::ErrorBody), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn approve_many(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<BulkApproveBody>,
) -> ApiResult<Json<Value>> {
    let actor = op.principal.id;
    let db = &state.kernel.db;
    let result = async {
        if !is_valid_id(&id) {
            return Err(invalid_id());
        }
        let names = bulk_names(&b.tools)?;
        let mut tx = db.begin().await?;
        let revision: Option<sqlx::types::Json<String>> =
            sqlx::query_scalar("SELECT to_jsonb(updated_at) FROM mcp_upstreams WHERE id = $1 FOR SHARE")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?;
        let revision = revision.ok_or_else(|| ApiError::new(Code::NotFound))?;
        if b.expected_upstream_updated_at != revision.0 {
            return Err(ApiError::with_message(
                Code::Conflict,
                "The upstream registration changed since it was reviewed.",
            )
            .field("/expected_upstream_updated_at")
            .fix("Reload the upstream registration and review the tools before approving them."));
        }
        // Locked in name order, so two bulk approvals cannot deadlock each other.
        let rows: Vec<Stored> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM mcp_upstream_tools
              WHERE upstream_id = $1 AND tool_name = ANY($2) ORDER BY tool_name FOR UPDATE",
            Stored::columns()
        )))
        .bind(&id)
        .bind(&names)
        .fetch_all(&mut *tx)
        .await?;
        let current: HashMap<&str, &Stored> = rows.iter().map(|r| (r.tool_name.as_str(), r)).collect();
        let mut approved = Vec::with_capacity(rows.len().min(MAX_BULK));
        for (i, t) in b.tools.iter().enumerate() {
            let name = t.tool_name.as_str();
            let at = format!("/tools/{i}/tool_name");
            let Some(stored) = current.get(name).copied() else {
                return Err(
                    ApiError::with_message(Code::NotFound, format!("Tool {name} is not pinned.")).field(at),
                );
            };
            if stored.removed_upstream {
                return Err(
                    ApiError::validation(format!("the upstream no longer lists tool {name}"))
                        .field(at)
                        .fix("Sync the upstream's tools; a removed tool cannot be approved."),
                );
            }
            if let Err(why) = stored.check() {
                return Err(ApiError::validation(format!(
                    "the definition of tool {name} cannot be checked: {why}"
                ))
                .field(at)
                .fix(SCHEMA_FIX));
            }
            if t.expected_sha256 != stored.definition_sha256 {
                return Err(ApiError::with_message(
                    Code::Conflict,
                    format!("The definition of tool {name} changed since it was reviewed."),
                )
                .field(format!("/tools/{i}/expected_sha256"))
                .fix("Review the current definitions, then approve their definition_sha256 values."));
            }
            approved.push(json!({ "tool_name": name, "definition_sha256": stored.definition_sha256 }));
        }
        sqlx::query(
            "UPDATE mcp_upstream_tools SET approved = true, approved_sha256 = definition_sha256,
                    approved_by = $3, approved_at = now()
              WHERE upstream_id = $1 AND tool_name = ANY($2)",
        )
        .bind(&id)
        .bind(&names)
        .bind(actor)
        .execute(&mut *tx)
        .await?;
        let count = approved.len();
        let detail = json!({ "count": count, "tools": approved });
        audit::record(
            &mut *tx,
            Event::success(actor, ctx.id, BULK_ACTION, (TARGET, &id), detail),
        )
        .await?;
        tx.commit().await?;
        Ok(json!({ "approved": count }))
    }
    .await;
    match result {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(refused(db, actor, BULK_ACTION, (TARGET, &id), &ctx, e).await),
    }
}
