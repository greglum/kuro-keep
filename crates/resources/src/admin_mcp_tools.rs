//! Pinned upstream MCP tools (`mcp_upstream_tools`): `GET /api/v1/admin/mcp-upstreams/{id}/tools`
//! lists what the last sync stored, and `PATCH .../tools/{tool}` approves or revokes one tool. An
//! approval names the hash and registration revision the operator reviewed and holds while the
//! stored definition keeps that hash; a sync that changes it clears the approval (`store`), and so
//! does a new endpoint (`admin_mcp_upstreams`). Only a tool whose `inputSchema` can be checked in
//! full (`mcp::schema_check::validate_schema`) can be approved.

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
    mcp::schema_check::validate_schema,
    state::State,
};

const TARGET: &str = "mcp_upstream_tool";

/// One tool as the operator sees it. `drifted` means the definition no longer has the hash that
/// was last approved.
pub(crate) const ITEM: &str = "jsonb_build_object(
    'upstream_id', t.upstream_id, 'tool_name', t.tool_name, 'title', t.title,
    'description', t.description, 'input_schema', t.input_schema, 'annotations', t.annotations,
    'input_schema_json', jsonb_pretty(t.input_schema), 'annotations_json', jsonb_pretty(t.annotations),
    'definition_sha256', t.definition_sha256, 'upstream_updated_at', u.updated_at, 'approved', t.approved,
    'approved_sha256', t.approved_sha256, 'approved_by', t.approved_by, 'approved_at', t.approved_at,
    'drifted', t.approved_sha256 IS NOT NULL AND t.approved_sha256 <> t.definition_sha256,
    'removed_upstream', t.removed_upstream, 'last_discovered_at', t.last_discovered_at)";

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
        "SELECT t.tool_name, {ITEM} FROM mcp_upstream_tools t
          JOIN mcp_upstreams u ON u.id = t.upstream_id
          WHERE t.upstream_id = $1 AND ($2::text IS NULL OR t.tool_name > $2)
          ORDER BY t.tool_name LIMIT $3"
    );
    let rows: Vec<(String, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&id)
        .bind(q.cursor.filter(|c| !c.contains('\0')))
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.0.clone()))
        .flatten();
    let items: Vec<Value> = rows.into_iter().map(|r| r.1).collect();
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
        let revision: Option<sqlx::types::Json<String>> = sqlx::query_scalar(
            "SELECT to_jsonb(updated_at) FROM mcp_upstreams WHERE id = $1 FOR SHARE",
        )
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
        let revision = revision.ok_or_else(|| ApiError::new(Code::NotFound))?;
        let current: Option<(String, bool, sqlx::types::Json<Value>)> = sqlx::query_as(
            "SELECT definition_sha256, removed_upstream, input_schema FROM mcp_upstream_tools
              WHERE upstream_id = $1 AND tool_name = $2 FOR UPDATE",
        )
        .bind(&id)
        .bind(&tool)
        .fetch_optional(&mut *tx)
        .await?;
        let (hash, removed, schema) = current.ok_or_else(|| ApiError::new(Code::NotFound))?;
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
            if expected != hash {
                return Err(ApiError::with_message(
                    Code::Conflict,
                    "The tool definition changed since it was reviewed.",
                )
                .field("/expected_sha256")
                .fix("Review the current definition, then approve its definition_sha256."));
            }
            let Some(expected_revision) = b.expected_upstream_updated_at.as_deref() else {
                return Err(ApiError::validation("approving a tool needs the registration revision you reviewed")
                    .field("/expected_upstream_updated_at"));
            };
            if expected_revision != revision.0 {
                return Err(ApiError::with_message(Code::Conflict, "The upstream registration changed since it was reviewed.")
                    .field("/expected_upstream_updated_at")
                    .fix("Reload the upstream registration and review the tool before approving it."));
            }
            if let Err(why) = validate_schema(&schema.0) {
                return Err(ApiError::validation(format!("the tool's input schema cannot be checked: {why}"))
                    .field("/approved")
                    .fix("Only a tool whose inputSchema uses the keywords listed in docs/MCP-UPSTREAMS.md can be approved."));
            }
        }
        let sql = format!(
            "UPDATE mcp_upstream_tools t SET approved = $3,
                    approved_sha256 = CASE WHEN $3 THEN definition_sha256 ELSE approved_sha256 END,
                    approved_by = CASE WHEN $3 THEN $4 ELSE approved_by END,
                    approved_at = CASE WHEN $3 THEN now() ELSE approved_at END
              FROM mcp_upstreams u
              WHERE t.upstream_id = $1 AND u.id = t.upstream_id AND t.tool_name = $2
              RETURNING {ITEM}"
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
