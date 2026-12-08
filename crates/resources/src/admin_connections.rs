//! Operator connection registry: `GET/POST /api/v1/admin/connections` and
//! `PATCH /api/v1/admin/connections/{id}`. Every mutation is audited, and audit detail never
//! carries the auth block. Responses show a secret only as `{ref, set}`. Protocol and preset
//! are fixed at creation. Any edit retires the cached clients of every model resource on the
//! connection, so the next request rebuilds them and re-reads the key (a rotated key in the
//! same reference included).

use axum::{Json, extract::State as AxState, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, Params, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    admin_resources::{ListQuery, refused, yes},
    connection::probe::{self, ConnectionTestResponse},
    connection::{self, Auth, COLUMNS, Preset, Protocol, Row, Settings, secrets},
    state::State,
};

/// Compare effective connection settings, treating trailing-slash differences on `base_url` as equal
/// because provider HTTP adapters strip trailing slashes.
fn settings_changed(prev: &Settings, next: &Settings) -> bool {
    let Settings {
        protocol: p_proto,
        preset: p_preset,
        base_url: p_url,
        region: p_region,
        api_version: p_ver,
        auth: p_auth,
        allow_private_network: p_priv,
    } = prev;
    let Settings {
        protocol: n_proto,
        preset: n_preset,
        base_url: n_url,
        region: n_region,
        api_version: n_ver,
        auth: n_auth,
        allow_private_network: n_priv,
    } = next;
    p_proto != n_proto
        || p_preset != n_preset
        || p_url.as_deref().map(|u| u.trim_end_matches('/'))
            != n_url.as_deref().map(|u| u.trim_end_matches('/'))
        || p_region != n_region
        || p_ver != n_ver
        || p_auth != n_auth
        || p_priv != n_priv
}

/// A connection credential must be in the connection scope (`connection::secrets`). The
/// error names the rule, never the reference.
async fn check_secret(state: &State, auth: &Auth) -> Result<(), ApiError> {
    match &auth.secret {
        Some(r) => secrets::check(r, &state.kernel.config.connection_secrets_dir)
            .await
            .map_err(ApiError::validation),
        None => Ok(()),
    }
}

#[utoipa::path(get, path = "/api/v1/admin/connections", tag = "connections", responses((status = 200, description = "Paged connections, secrets as {ref, set}", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    let limit = page_limit(q.limit);
    let sql =
        format!("SELECT {COLUMNS} FROM connections WHERE ($1::text IS NULL OR id > $1) ORDER BY id LIMIT $2");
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
    protocol: Protocol,
    #[serde(default)]
    preset: Option<Preset>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    api_version: Option<String>,
    #[serde(default)]
    auth: Auth,
    #[serde(default)]
    allow_private_network: bool,
    #[serde(default = "yes")]
    enabled: bool,
}

#[utoipa::path(post, path = "/api/v1/admin/connections", tag = "connections", request_body = serde_json::Value, responses((status = 201, description = "The connection", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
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
        kernel::id::check_display_name(&b.display_name)?;
        let mut s = Settings {
            protocol: b.protocol,
            preset: b.preset,
            base_url: b.base_url.clone(),
            region: b.region.clone(),
            api_version: b.api_version.clone(),
            auth: b.auth.clone(),
            allow_private_network: b.allow_private_network,
        };
        s.normalize()?;
        s.check_deployment(state.kernel.config.dev_fixture_providers)?;
        check_secret(&state, &s.auth).await?;
        let mut tx = db.begin().await?;
        let sql = format!(
            "INSERT INTO connections (id, display_name, protocol, preset, base_url, region, api_version, auth,
                    allow_private_network, enabled, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
             ON CONFLICT (id) DO NOTHING RETURNING {COLUMNS}"
        );
        let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&b.id)
            .bind(&b.display_name)
            .bind(s.protocol)
            .bind(s.preset)
            .bind(&s.base_url)
            .bind(&s.region)
            .bind(&s.api_version)
            .bind(sqlx::types::Json(&s.auth))
            .bind(s.allow_private_network)
            .bind(b.enabled)
            .bind(actor)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| kernel::id::id_taken("A connection", &b.id))?;
        let detail = json!({ "protocol": s.protocol, "preset": s.preset, "enabled": b.enabled });
        let ev = Event::success(actor, ctx.id, "connection.create", ("connection", &b.id), detail);
        audit::record(&mut *tx, ev).await?;
        tx.commit().await?;
        Ok(row.redacted(&state.kernel.config.connection_secrets_dir).await)
    }
    .await;
    match result {
        Ok(v) => Ok((StatusCode::CREATED, Json(v))),
        Err(e) => Err(refused(db, actor, "connection.create", ("connection", &b.id), &ctx, e).await),
    }
}

/// Omitted fields keep their values; `null` clears `base_url` (back to the preset default),
/// `region` or `api_version`. Protocol and preset cannot change. An empty patch is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchBody {
    display_name: Option<String>,
    #[serde(default, deserialize_with = "kernel::nullable")]
    base_url: Option<Option<String>>,
    #[serde(default, deserialize_with = "kernel::nullable")]
    region: Option<Option<String>>,
    #[serde(default, deserialize_with = "kernel::nullable")]
    api_version: Option<Option<String>>,
    auth: Option<Auth>,
    allow_private_network: Option<bool>,
    enabled: Option<bool>,
}

impl PatchBody {
    fn changed(&self) -> Vec<&'static str> {
        [
            ("display_name", self.display_name.is_some()),
            ("base_url", self.base_url.is_some()),
            ("region", self.region.is_some()),
            ("api_version", self.api_version.is_some()),
            ("auth", self.auth.is_some()),
            ("allow_private_network", self.allow_private_network.is_some()),
            ("enabled", self.enabled.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, set)| set.then_some(name))
        .collect()
    }
}

#[utoipa::path(patch, path = "/api/v1/admin/connections/{id}", tag = "connections", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "The connection", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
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
        if b.changed().is_empty() {
            return Err(ApiError::validation("a patch must change at least one field"));
        }
        if let Some(n) = &b.display_name {
            kernel::id::check_display_name(n)?;
        }
        let mut tx = db.begin().await?;
        let sql = format!("SELECT {COLUMNS} FROM connections WHERE id = $1 FOR UPDATE");
        let current: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| ApiError::new(Code::NotFound))?;
        let prev_settings = current.settings();
        let mut s = prev_settings.clone();
        s.base_url = b.base_url.clone().unwrap_or(s.base_url);
        s.region = b.region.clone().unwrap_or(s.region);
        s.api_version = b.api_version.clone().unwrap_or(s.api_version);
        s.auth = b.auth.clone().unwrap_or(s.auth);
        s.allow_private_network = b.allow_private_network.unwrap_or(s.allow_private_network);
        // A patch that only renames or enables/disables skips the settings checks, so a row
        // saved under older rules can still be renamed or disabled; admission
        // (`connection::resolve`) refuses an unsafe row whatever the patch did.
        let settings = b.region.is_some() || b.api_version.is_some();
        let reach = b.base_url.is_some() || b.auth.is_some() || b.allow_private_network.is_some();
        let enabled_changed = b.enabled.is_some_and(|e| e != current.enabled);
        if settings || reach {
            s.normalize()?;
            s.check_deployment(state.kernel.config.dev_fixture_providers)?;
            check_secret(&state, &s.auth).await?;
        }
        let functional = settings_changed(&prev_settings, &s) || enabled_changed;
        // Going public (the flag, or an endpoint that is or resolves to a public address) or
        // adding a credential makes every model on the connection a possible paid call. Only
        // edits to those fields are checked, so a non-exempt connection can still be renamed
        // or disabled; admission refuses its unpriced calls either way.
        if reach && !connection::pricing_exempt(&s).await {
            connection::check_priced_users(&mut tx, &id).await?;
        }
        let sql = format!(
            "UPDATE connections SET display_name = $2, base_url = $3, region = $4, api_version = $5, auth = $6,
                    allow_private_network = $7, enabled = $8, updated_at = now()
              WHERE id = $1 RETURNING {COLUMNS}"
        );
        let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&id)
            .bind(b.display_name.as_ref().unwrap_or(&current.display_name))
            .bind(&s.base_url)
            .bind(&s.region)
            .bind(&s.api_version)
            .bind(sqlx::types::Json(&s.auth))
            .bind(s.allow_private_network)
            .bind(b.enabled.unwrap_or(current.enabled))
            .fetch_one(&mut *tx)
            .await?;
        let mut detail = json!({ "fields": b.changed(), "enabled": row.enabled });
        if b.base_url.is_some() {
            detail["base_url"] = json!({ "old": current.base_url, "new": row.base_url });
        }
        let ev = Event::success(actor, ctx.id, "connection.update", ("connection", &id), detail);
        audit::record(&mut *tx, ev).await?;
        let users: Vec<String> = sqlx::query_scalar(
            "SELECT r.id FROM resources r
               JOIN resource_revisions v ON v.resource_id = r.id AND v.revision = r.current_revision
              WHERE r.kind = 'model' AND v.config->>'connection' = $1",
        )
        .bind(&id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        for resource in &users {
            if functional {
                state.retire_and_reset_health(resource);
            } else {
                state.retire(resource);
            }
        }
        Ok(row.redacted(&state.kernel.config.connection_secrets_dir).await)
    }
    .await;
    match result {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(refused(db, actor, "connection.update", ("connection", &id), &ctx, e).await),
    }
}

#[utoipa::path(
    post, path = "/api/v1/admin/connections/{id}/test", tag = "connections",
    params(("id" = String, Path, description = "Connection ID")),
    responses(
        (status = 200, description = "Endpoint reachability and secret resolution", body = ConnectionTestResponse),
        (status = 404, description = "Connection not found", body = kernel::openapi::ErrorBody),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody),
    )
)]
pub async fn test(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<Json<ConnectionTestResponse>> {
    let actor = op.principal.id;
    let db = &state.kernel.db;
    let target = ("connection", id.as_str());
    let result = async {
        if !kernel::id::is_valid_id(&id) {
            return Err(kernel::id::invalid_id());
        }
        let _permit = state
            .connection_probes
            .clone()
            .try_acquire_owned()
            .map_err(|_| ApiError::new(Code::Overloaded))?;
        let row = connection::load(&mut *db.acquire().await?, &id)
            .await?
            .ok_or_else(|| ApiError::new(Code::NotFound))?;
        let info = probe::test(
            row,
            &state.kernel.config.connection_secrets_dir,
            state.kernel.config.dev_fixture_providers,
        )
        .await;
        let detail = json!({
            "ok": info.ok, "secret_resolved": info.secret_resolved, "latency_ms": info.latency_ms,
        });
        audit::record(
            db,
            Event::success(actor, ctx.id, "connection.test", target, detail),
        )
        .await?;
        Ok(Json(info))
    }
    .await;
    match result {
        Ok(info) => Ok(info),
        Err(e) => Err(refused(db, actor, "connection.test", target, &ctx, e).await),
    }
}
