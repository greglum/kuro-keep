//! Operator registry of upstream MCP servers: `GET/POST /api/v1/admin/mcp-upstreams` and
//! `PATCH/DELETE /api/v1/admin/mcp-upstreams/{id}`. No route here makes a DNS lookup or an
//! outbound connection. `enabled` lets `/mcp` serve the upstream's approved and granted tools
//! (`crate::mcp::upstream_tools`); it defaults to false. A new `endpoint_url` clears every tool
//! approval of the upstream in the same transaction. Every mutation is audited, and
//! audit detail never carries the auth block. Responses show a secret only as `{ref, set}`.

use axum::{Json, extract::State as AxState, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, Params, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    id::{check_display_name, id_taken, invalid_id, is_valid_id},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    admin_resources::{ListQuery, delete_audited, refused},
    connection::Auth,
    mcp_upstreams::{COLUMNS, Row, Settings},
    state::State,
};

const TARGET: &str = "mcp_upstream";

#[utoipa::path(get, path = "/api/v1/admin/mcp-upstreams", tag = "mcp-upstreams", responses((status = 200, description = "Paged upstream MCP registrations, secrets as {ref, set}", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    let limit = page_limit(q.limit);
    let sql = format!(
        "SELECT {COLUMNS} FROM mcp_upstreams WHERE ($1::text IS NULL OR id > $1) ORDER BY id LIMIT $2"
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(q.cursor)
        .bind(limit)
        .fetch_all(&state.kernel.db)
        .await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.id.clone()))
        .flatten();
    let dir = &state.kernel.config.connection_secrets_dir;
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        items.push(row.redacted(dir).await);
    }
    Ok(Json(json!({ "items": items, "next_cursor": next })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    id: String,
    display_name: String,
    endpoint_url: String,
    #[serde(default)]
    auth: Auth,
    #[serde(default)]
    allow_private_network: bool,
    #[serde(default)]
    enabled: bool,
}

#[utoipa::path(post, path = "/api/v1/admin/mcp-upstreams", tag = "mcp-upstreams", request_body = serde_json::Value, responses((status = 201, description = "The upstream MCP registration", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn create(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    Body(b): Body<CreateBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = op.principal.id;
    let db = &state.kernel.db;
    let dir = &state.kernel.config.connection_secrets_dir;
    let result = async {
        if !is_valid_id(&b.id) {
            return Err(invalid_id());
        }
        check_display_name(&b.display_name)?;
        let s = Settings {
            endpoint_url: b.endpoint_url.clone(),
            auth: b.auth.clone(),
            allow_private_network: b.allow_private_network,
        };
        s.validate(dir).await?;
        let mut tx = db.begin().await?;
        let sql = format!(
            "INSERT INTO mcp_upstreams (id, display_name, endpoint_url, auth, allow_private_network, enabled, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (id) DO NOTHING RETURNING {COLUMNS}"
        );
        let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&b.id)
            .bind(&b.display_name)
            .bind(&s.endpoint_url)
            .bind(sqlx::types::Json(&s.auth))
            .bind(s.allow_private_network)
            .bind(b.enabled)
            .bind(actor)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| id_taken("An MCP upstream", &b.id))?;
        let detail = json!({
            "endpoint_url": row.endpoint_url,
            "allow_private_network": row.allow_private_network,
            "enabled": row.enabled,
        });
        let ev = Event::success(actor, ctx.id, "mcp_upstream.create", (TARGET, &b.id), detail);
        audit::record(&mut *tx, ev).await?;
        tx.commit().await?;
        Ok(row.redacted(dir).await)
    }
    .await;
    match result {
        Ok(v) => Ok((StatusCode::CREATED, Json(v))),
        Err(e) => Err(refused(db, actor, "mcp_upstream.create", (TARGET, &b.id), &ctx, e).await),
    }
}

/// Omitted fields keep their values. An empty patch is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchBody {
    display_name: Option<String>,
    endpoint_url: Option<String>,
    auth: Option<Auth>,
    allow_private_network: Option<bool>,
    enabled: Option<bool>,
}

impl PatchBody {
    fn changed(&self) -> Vec<&'static str> {
        [
            ("display_name", self.display_name.is_some()),
            ("endpoint_url", self.endpoint_url.is_some()),
            ("auth", self.auth.is_some()),
            ("allow_private_network", self.allow_private_network.is_some()),
            ("enabled", self.enabled.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, set)| set.then_some(name))
        .collect()
    }
}

#[utoipa::path(patch, path = "/api/v1/admin/mcp-upstreams/{id}", tag = "mcp-upstreams", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "The upstream MCP registration", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn patch(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<PatchBody>,
) -> ApiResult<Json<Value>> {
    let actor = op.principal.id;
    let db = &state.kernel.db;
    let dir = &state.kernel.config.connection_secrets_dir;
    let result = async {
        if !is_valid_id(&id) {
            return Err(invalid_id());
        }
        let changed = b.changed();
        if changed.is_empty() {
            return Err(ApiError::validation("a patch must change at least one field"));
        }
        if let Some(name) = &b.display_name {
            check_display_name(name)?;
        }
        let mut tx = db.begin().await?;
        let sql = format!("SELECT {COLUMNS} FROM mcp_upstreams WHERE id = $1 FOR UPDATE");
        let current: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| ApiError::new(Code::NotFound))?;
        let mut s = current.settings();
        s.endpoint_url = b.endpoint_url.clone().unwrap_or(s.endpoint_url);
        s.auth = b.auth.clone().unwrap_or(s.auth);
        s.allow_private_network = b.allow_private_network.unwrap_or(s.allow_private_network);
        // The endpoint, credential and network flag are safe or not as one combination, so a
        // change to any of them checks all three.
        if b.endpoint_url.is_some() || b.auth.is_some() || b.allow_private_network.is_some() {
            s.validate(dir).await?;
        }
        // The revision hint was read through the old endpoint, credential and network policy,
        // so a change to any of them makes it unknown again. A name or `enabled` patch keeps it.
        let sql = format!(
            "UPDATE mcp_upstreams SET display_name = $2, endpoint_url = $3, auth = $4, allow_private_network = $5,
                    enabled = $6, updated_at = now(),
                    negotiated_protocol_version = CASE WHEN $7 THEN NULL ELSE negotiated_protocol_version END
              WHERE id = $1 RETURNING {COLUMNS}"
        );
        let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&id)
            .bind(b.display_name.as_ref().unwrap_or(&current.display_name))
            .bind(&s.endpoint_url)
            .bind(sqlx::types::Json(&s.auth))
            .bind(s.allow_private_network)
            .bind(b.enabled.unwrap_or(current.enabled))
            .bind(s != current.settings())
            .fetch_one(&mut *tx)
            .await?;
        let mut detail = json!({ "fields": changed });
        if current.enabled != row.enabled {
            detail["enabled"] = json!(row.enabled);
        }
        if current.endpoint_url != row.endpoint_url {
            detail["endpoint_url"] = json!({ "old": current.endpoint_url, "new": row.endpoint_url });
            // Another endpoint may be another server: no tool keeps an approval made for the old
            // one, even for a definition with the same hash, and no stored definition can be
            // approved until a sync reads it from the new endpoint.
            let cleared = sqlx::query(
                "UPDATE mcp_upstream_tools SET approved = false, approved_sha256 = NULL, approved_by = NULL,
                        approved_at = NULL
                  WHERE upstream_id = $1 AND (approved OR approved_sha256 IS NOT NULL)",
            )
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            sqlx::query("UPDATE mcp_upstream_tools SET removed_upstream = true WHERE upstream_id = $1")
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            detail["unapproved"] = json!(cleared.rows_affected());
        }
        let ev = Event::success(actor, ctx.id, "mcp_upstream.update", (TARGET, &id), detail);
        audit::record(&mut *tx, ev).await?;
        tx.commit().await?;
        Ok(row.redacted(dir).await)
    }
    .await;
    match result {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(refused(db, actor, "mcp_upstream.update", (TARGET, &id), &ctx, e).await),
    }
}

#[utoipa::path(delete, path = "/api/v1/admin/mcp-upstreams/{id}", tag = "mcp-upstreams", params(("id" = String, Path)), responses((status = 200, description = "Deleted upstream MCP registration", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn remove(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    let actor = op.principal.id;
    let sql = "DELETE FROM mcp_upstreams WHERE id = $1";
    match delete_audited(
        &state,
        &ctx,
        actor,
        id.clone(),
        sql,
        ("mcp_upstream.delete", TARGET),
    )
    .await
    {
        Ok(v) => Ok(v),
        Err(e) => Err(refused(
            &state.kernel.db,
            actor,
            "mcp_upstream.delete",
            (TARGET, &id),
            &ctx,
            e,
        )
        .await),
    }
}
