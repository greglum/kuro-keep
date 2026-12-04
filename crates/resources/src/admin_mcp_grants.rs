//! Per-tool grants on one upstream: `GET/POST/DELETE /api/v1/admin/mcp-upstreams/{id}/grants`.
//! A caller reaches an upstream tool only with an app grant for its key's app and a user or group
//! grant for itself, on that one `(upstream, tool)` (`crate::mcp::upstream_tools`). Changes are
//! audited as `mcp_tool_grant.create` and `mcp_tool_grant.delete`, refusals included.

use axum::{Json, extract::State as AxState, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    id::is_valid_id,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{admin_mcp_tools::check_upstream, admin_resources::refused, state::State};

const TARGET: &str = "mcp_upstream_tool";

#[utoipa::path(get, path = "/api/v1/admin/mcp-upstreams/{id}/grants", tag = "mcp-upstreams", params(("id" = String, Path)), responses((status = 200, description = "App, user and group grants on this upstream's tools", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    AxState(state): AxState<State>,
    _op: Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    let mut conn = state.kernel.db.acquire().await?;
    check_upstream(&mut conn, &id).await?;
    // shortcut: unpaged, as one upstream has at most 200 tools; page it when grants grow past that.
    let (apps, users, groups): (Value, Value, Value) = sqlx::query_as(
        "SELECT
           (SELECT COALESCE(jsonb_agg(jsonb_build_object('app_id', app_id, 'tool_name', tool_name,
                    'granted_by', granted_by, 'created_at', created_at) ORDER BY app_id, tool_name), '[]')
              FROM app_mcp_tool_grants WHERE upstream_id = $1),
           (SELECT COALESCE(jsonb_agg(jsonb_build_object('principal_id', principal_id, 'tool_name', tool_name,
                    'granted_by', granted_by, 'created_at', created_at) ORDER BY principal_id, tool_name), '[]')
              FROM user_mcp_tool_grants WHERE upstream_id = $1),
           (SELECT COALESCE(jsonb_agg(jsonb_build_object('group_id', group_id, 'tool_name', tool_name,
                    'granted_by', granted_by, 'created_at', created_at) ORDER BY group_id, tool_name), '[]')
              FROM group_mcp_tool_grants WHERE upstream_id = $1)",
    )
    .bind(&id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Json(
        json!({ "app_grants": apps, "user_grants": users, "group_grants": groups }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantBody {
    /// `app`, `user` or `group`.
    kind: String,
    /// An app id, a principal UUID or a group id.
    target_id: String,
    tool_name: String,
}

#[utoipa::path(post, path = "/api/v1/admin/mcp-upstreams/{id}/grants", tag = "mcp-upstreams", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 201, description = "Created (`200` with `changed: 0` when it existed)", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn grant(
    state: AxState<State>,
    ctx: RequestCtx,
    op: Operator,
    id: PathArgs<String>,
    body: Body<GrantBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let v = change(state, ctx, op, id, body, true).await?;
    let status = match v["changed"] == 1 {
        true => StatusCode::CREATED,
        false => StatusCode::OK,
    };
    Ok((status, Json(v)))
}

#[utoipa::path(delete, path = "/api/v1/admin/mcp-upstreams/{id}/grants", tag = "mcp-upstreams", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "The change", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn revoke(
    state: AxState<State>,
    ctx: RequestCtx,
    op: Operator,
    id: PathArgs<String>,
    body: Body<GrantBody>,
) -> ApiResult<Json<Value>> {
    Ok(Json(change(state, ctx, op, id, body, false).await?))
}

/// The grant table, its target column, and the table the target must exist in.
fn table(kind: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match kind {
        "app" => Some(("app_mcp_tool_grants", "app_id", "apps")),
        "user" => Some(("user_mcp_tool_grants", "principal_id", "principals")),
        "group" => Some(("group_mcp_tool_grants", "group_id", "groups")),
        _ => None,
    }
}

async fn change(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<GrantBody>,
    add: bool,
) -> ApiResult<Value> {
    let actor = op.principal.id;
    let action = if add {
        "mcp_tool_grant.create"
    } else {
        "mcp_tool_grant.delete"
    };
    let target = format!("{id}/{}", b.tool_name);
    let db = &state.kernel.db;
    let result = async {
        let (grants, column, owner) = table(&b.kind)
            .ok_or_else(|| ApiError::validation("kind must be app, user or group").field("/kind"))?;
        // The target is compared as text, so a principal is written as its canonical UUID.
        let target_id = match b.kind.as_str() {
            "user" => uuid::Uuid::parse_str(&b.target_id).ok().map(|u| u.to_string()),
            _ => is_valid_id(&b.target_id).then(|| b.target_id.clone()),
        };
        let Some(target_id) = target_id else {
            return Err(
                ApiError::validation("target_id must be an app id, a principal UUID or a group id")
                    .field("/target_id"),
            );
        };
        let mut tx = db.begin().await?;
        check_upstream(&mut tx, &id).await?;
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM mcp_upstream_tools WHERE upstream_id = $1 AND tool_name = $2),
                    EXISTS (SELECT 1 FROM {owner} WHERE id::text = $3)"
        );
        let (tool, who): (bool, bool) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&id)
            .bind(&b.tool_name)
            .bind(&target_id)
            .fetch_one(&mut *tx)
            .await?;
        if add && !(tool && who) {
            let what = if tool { "target" } else { "tool" };
            return Err(ApiError::with_message(
                Code::NotFound,
                format!("The {what} was not found."),
            ));
        }
        let sql = match add {
            true => format!(
                "INSERT INTO {grants} ({column}, upstream_id, tool_name, granted_by)
                 SELECT {column}, $2, $3, $4 FROM (SELECT id AS {column} FROM {owner} WHERE id::text = $1) o
                 ON CONFLICT DO NOTHING"
            ),
            false => format!(
                "DELETE FROM {grants} WHERE {column}::text = $1 AND upstream_id = $2 AND tool_name = $3"
            ),
        };
        let q = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&target_id)
            .bind(&id)
            .bind(&b.tool_name);
        let q = if add { q.bind(actor) } else { q };
        let n = q.execute(&mut *tx).await?.rows_affected();
        let detail = json!({ "kind": b.kind, "target_id": target_id, "changed": n });
        if n > 0 {
            let ev = Event::success(actor, ctx.id, action, (TARGET, &target), detail.clone());
            audit::record(&mut *tx, ev).await?;
        }
        tx.commit().await?;
        let mut v = detail;
        v["upstream_id"] = json!(id);
        v["tool_name"] = json!(b.tool_name);
        Ok(v)
    }
    .await;
    match result {
        Ok(v) => Ok(v),
        Err(e) => Err(refused(db, actor, action, (TARGET, &target), &ctx, e).await),
    }
}
