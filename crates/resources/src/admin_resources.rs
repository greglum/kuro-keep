//! Operator resource registry: create, enable/disable, versioned revisions, corpora listing.
//! Every mutation is audited. Revising or disabling retires cached clients and pools.

use axum::{Json, extract::State as AxState, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, Params, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    id::{invalid_id, is_valid_id},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    config::{ResourceConfig, load_revision, redact},
    connection,
    state::{Client, State},
};

#[derive(Deserialize)]
pub(crate) struct AppListQuery {
    app_id: Option<String>,
    limit: Option<i64>,
}

impl AppListQuery {
    pub(crate) fn into_parts(self) -> ApiResult<(Option<String>, i64)> {
        if self.app_id.as_deref().is_some_and(|id| !is_valid_id(id)) {
            return Err(invalid_id());
        }
        Ok((self.app_id, page_limit(self.limit)))
    }
}

/// A page of resources or connections.
#[derive(Deserialize)]
pub struct ListQuery {
    pub(crate) limit: Option<i64>,
    pub(crate) cursor: Option<String>,
}

/// Audit a refused admin mutation (resource, connection or corpus grant) outside the
/// rolled-back transaction, with only its error code.
pub(crate) async fn refused(
    db: &PgPool,
    actor: Uuid,
    action: &str,
    target: (&str, &str),
    ctx: &RequestCtx,
    e: ApiError,
) -> ApiError {
    let detail = json!({ "code": e.code.as_str() });
    audit::refused(db, actor, ctx.id, action, target, detail).await;
    e
}

/// Delete the row that `sql` selects by `$1 = id`, auditing success in the same transaction.
pub(crate) async fn delete_audited(
    state: &State,
    ctx: &RequestCtx,
    actor: Uuid,
    id: String,
    sql: &'static str,
    (action, target_kind): (&str, &str),
) -> ApiResult<Json<Value>> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    let mut tx = state.kernel.db.begin().await?;
    let done = sqlx::query(sql).bind(&id).execute(&mut *tx).await?;
    if done.rows_affected() == 0 {
        return Err(ApiError::new(Code::NotFound));
    }
    let target = (target_kind, id.as_str());
    audit::record(&mut *tx, Event::success(actor, ctx.id, action, target, json!({}))).await?;
    tx.commit().await?;
    Ok(Json(json!({ "deleted": true, "id": id })))
}

/// A `resources` insert failure: a `CHECK` violation (`23514`: the id or kind rule in SQL, both
/// already checked above) is the caller's; anything else is internal and logged.
fn insert_error(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("23514") => {
            ApiError::new(Code::ValidationFailed)
        }
        _ => ApiError::from(e),
    }
}

/// A model resource that names a connection: it exists and serves every declared capability.
/// The inline fixture provider needs `dev_fixture_providers`, and SQL Server `experimental_sqlserver`.
async fn check_connection(
    state: &State,
    conn: &mut sqlx::PgConnection,
    cfg: &ResourceConfig,
) -> Result<(), ApiError> {
    match cfg {
        ResourceConfig::Model(m) => {
            connection::fixture_allowed(m, state.kernel.config.dev_fixture_providers)
                .map_err(|_| ApiError::validation(connection::FIXTURE_RULE))?;
            connection::check_resource(conn, m, &cfg.capabilities()).await
        }
        ResourceConfig::Sql(c) => {
            crate::sql::engine_allowed(&state.kernel, c.engine).map_err(ApiError::validation)?;
            cfg.check_database_ref(&state.kernel).await
        }
        ResourceConfig::Vector(v) => match &v.connection {
            Some(id) => crate::search::config::check_connection(conn, v, id).await,
            None => cfg.check_database_ref(&state.kernel).await,
        },
    }
}

#[utoipa::path(get, path = "/api/v1/admin/resources", tag = "resources", responses((status = 200, description = "Paged resources", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    let limit = page_limit(q.limit);
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT r.id, jsonb_build_object('id', r.id, 'kind', r.kind, 'display_name', r.display_name,
                  'enabled', r.enabled, 'current_revision', r.current_revision, 'capabilities', v.capabilities,
                  'config', v.config)
           FROM resources r JOIN resource_revisions v ON v.resource_id = r.id AND v.revision = r.current_revision
          WHERE ($1::text IS NULL OR r.id > $1) ORDER BY r.id LIMIT $2",
    )
    .bind(q.cursor)
    .bind(limit)
    .fetch_all(&state.kernel.db)
    .await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.0.clone()))
        .flatten();
    let mut items = Vec::with_capacity(rows.len());
    for (_, mut item) in rows {
        item["config"] = redact(&state.kernel, &item["config"]).await;
        items.push(item);
    }
    Ok(Json(json!({ "items": items, "next_cursor": next })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    id: String,
    kind: String,
    display_name: String,
    config: Value,
    #[serde(default = "yes")]
    enabled: bool,
}

pub(crate) fn yes() -> bool {
    true
}

#[utoipa::path(post, path = "/api/v1/admin/resources", tag = "resources", request_body = serde_json::Value, responses((status = 201, description = "The resource, config redacted", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn create(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    Body(b): Body<CreateBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = op.principal.id;
    let db = &state.kernel.db;
    let result = async {
        if !kernel::id::is_valid_id(&b.id) {
            return Err(kernel::id::invalid_id());
        }
        let cfg = ResourceConfig::parse(&b.kind, b.config.clone())?;
        kernel::id::check_display_name(&b.display_name)?;
        let mut tx = crate::routing::begin_shared_id_creation(db, &b.id).await?;
        let route_exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM model_routes WHERE id = $1)",
        )
        .bind(&b.id)
        .fetch_one(&mut *tx)
        .await?;
        if route_exists {
            return Err(kernel::id::id_taken("A model route", &b.id));
        }
        check_connection(&state, &mut tx, &cfg).await?;
        let inserted = sqlx::query(
            "INSERT INTO resources (id, kind, display_name, enabled, current_revision) VALUES ($1, $2, $3, $4, 1)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&b.id)
        .bind(&b.kind)
        .bind(&b.display_name)
        .bind(b.enabled)
        .execute(&mut *tx)
        .await
        .map_err(insert_error)?;
        if inserted.rows_affected() == 0 {
            return Err(kernel::id::id_taken("A resource", &b.id));
        }
        sqlx::query(
            "INSERT INTO resource_revisions (resource_id, revision, config, capabilities, created_by) VALUES ($1, 1, $2, $3, $4)",
        )
        .bind(&b.id)
        .bind(cfg.to_value())
        .bind(cfg.capabilities())
        .bind(actor)
        .execute(&mut *tx)
        .await?;
        let ev = Event::success(actor, ctx.id, "resource.create", ("resource", &b.id), json!({ "kind": b.kind, "revision": 1 }));
        audit::record(&mut *tx, ev).await?;
        tx.commit().await?;
        Ok(json!({ "id": b.id, "kind": b.kind, "current_revision": 1, "config": redact(&state.kernel, &cfg.to_value()).await }))
    }
    .await;
    match result {
        Ok(v) => Ok((StatusCode::CREATED, Json(v))),
        Err(e) => Err(refused(db, actor, "resource.create", ("resource", &b.id), &ctx, e).await),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchBody {
    enabled: Option<bool>,
    display_name: Option<String>,
}

#[utoipa::path(patch, path = "/api/v1/admin/resources/{id}", tag = "resources", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "The resource", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn patch(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<PatchBody>,
) -> ApiResult<Json<Value>> {
    let actor = op.principal.id;
    let db = &state.kernel.db;
    let result = async {
        if let Some(n) = &b.display_name {
            kernel::id::check_display_name(n)?;
        }
        let mut tx = db.begin().await?;
        let prev_enabled: Option<bool> =
            sqlx::query_scalar("SELECT enabled FROM resources WHERE id = $1 FOR UPDATE")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?;
        let prev_enabled = prev_enabled.ok_or_else(|| ApiError::new(Code::NotFound))?;
        let (enabled, name): (bool, String) = sqlx::query_as(
            "UPDATE resources SET enabled = COALESCE($2, enabled), display_name = COALESCE($3, display_name),
                    updated_at = now() WHERE id = $1 RETURNING enabled, display_name",
        )
        .bind(&id)
        .bind(b.enabled)
        .bind(&b.display_name)
        .fetch_one(&mut *tx)
        .await?;
        let ev = Event::success(
            actor,
            ctx.id,
            "resource.update",
            ("resource", &id),
            json!({ "enabled": enabled }),
        );
        audit::record(&mut *tx, ev).await?;
        tx.commit().await?;
        Ok((
            json!({ "id": id, "enabled": enabled, "display_name": name }),
            enabled != prev_enabled,
        ))
    }
    .await;
    match result {
        Ok((v, enabled_changed)) => {
            if enabled_changed {
                state.retire_and_reset_health(&id);
            } else {
                state.retire(&id);
            }
            Ok(Json(v))
        }
        Err(e) => Err(refused(db, actor, "resource.update", ("resource", &id), &ctx, e).await),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionBody {
    config: Value,
    expected_revision: Option<i32>,
}

#[utoipa::path(post, path = "/api/v1/admin/resources/{id}/revisions", tag = "resources", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 201, description = "The new revision", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn revise(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<RevisionBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = op.principal.id;
    let db = &state.kernel.db;
    let result = async {
        let mut tx = db.begin().await?;
        let (kind, current): (String, i32) =
            sqlx::query_as("SELECT kind, current_revision FROM resources WHERE id = $1 FOR UPDATE")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| ApiError::new(Code::NotFound))?;
        if b.expected_revision.is_some_and(|e| e != current) {
            return Err(ApiError::new(Code::Conflict));
        }
        let cfg = ResourceConfig::parse(&kind, b.config.clone())?;
        check_connection(&state, &mut tx, &cfg).await?;
        let prev_config: Option<Value> = sqlx::query_scalar(
            "SELECT config FROM resource_revisions WHERE resource_id = $1 AND revision = $2",
        )
        .bind(&id)
        .bind(current)
        .fetch_optional(&mut *tx)
        .await?;
        let next_config = cfg.to_value();
        let prev_normalized = prev_config
            .and_then(|v| ResourceConfig::parse(&kind, v).ok())
            .map(|c| c.to_value());
        let config_changed = prev_normalized.as_ref() != Some(&next_config);
        let next = current + 1;
        sqlx::query(
            "INSERT INTO resource_revisions (resource_id, revision, config, capabilities, created_by) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&id)
        .bind(next)
        .bind(&next_config)
        .bind(cfg.capabilities())
        .bind(actor)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE resources SET current_revision = $2, updated_at = now() WHERE id = $1")
            .bind(&id)
            .bind(next)
            .execute(&mut *tx)
            .await?;
        let ev = Event::success(actor, ctx.id, "resource.revise", ("resource", &id), json!({ "revision": next }));
        audit::record(&mut *tx, ev).await?;
        tx.commit().await?;
        Ok((
            json!({ "id": id, "current_revision": next, "capabilities": cfg.capabilities(), "config": redact(&state.kernel, &next_config).await }),
            config_changed,
        ))
    }
    .await;
    match result {
        Ok((v, config_changed)) => {
            if config_changed {
                state.retire_and_reset_health(&id);
            } else {
                state.retire(&id);
            }
            Ok((StatusCode::CREATED, Json(v)))
        }
        Err(e) => Err(refused(db, actor, "resource.revise", ("resource", &id), &ctx, e).await),
    }
}

#[utoipa::path(get, path = "/api/v1/admin/resources/{id}/corpora", tag = "resources", params(("id" = String, Path)), responses((status = 200, description = "Corpora of a vector resource", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn corpora(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    _op: Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    let mut conn = state.kernel.db.acquire().await?;
    let rev: i32 = sqlx::query_scalar("SELECT current_revision FROM resources WHERE id = $1")
        .bind(&id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| ctx.err(Code::NotFound))?;
    let (_, cfg, _) = load_revision(&mut conn, &id, rev).await?;
    drop(conn);
    let ResourceConfig::Vector(v) = &cfg else {
        return Err(ctx.err(Code::UnsupportedCapability));
    };
    let Some((_, schema)) = v.pgvector() else {
        return Ok(Json(json!({ "items": crate::search::view::store_corpora(v) })));
    };
    let Client::Pool(pool) = state.client(&id, rev, &cfg).await? else {
        return Err(ApiError::internal("vector resource built a non-pool client"));
    };
    let items = crate::search::pgvector::list_corpora(&pool, schema).await?;
    Ok(Json(json!({ "items": items })))
}
