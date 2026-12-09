//! Operator app registry: create, list and update apps, including the response header policy
//! (its rule lives in `releases::headers`, which serves it).
//! Create and update are shared with the `app-ensure` CLI.

use axum::{Json, extract::State, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, Kernel, Params, PathArgs,
    audit::{self, Actor},
    context::{Operator, RequestCtx},
    id::{DISPLAY_NAME_RULE, ID_RULE, id_taken, is_valid_display_name, is_valid_id},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::AccessState;

fn check_visibility(v: &str) -> Result<(), String> {
    match v {
        "public" | "protected" => Ok(()),
        _ => Err("asset_visibility must be public or protected".into()),
    }
}

fn valid_cursor(c: &str) -> bool {
    c.len() <= 64 && c.bytes().all(|b| (0x21..0x7f).contains(&b))
}

pub fn validate_app_fields(
    id: &str,
    display_name: &str,
    asset_visibility: &str,
    header_policy: Option<&Map<String, Value>>,
) -> Result<(), String> {
    if !is_valid_id(id) {
        return Err(ID_RULE.to_owned());
    }
    if !is_valid_display_name(display_name) {
        return Err(DISPLAY_NAME_RULE.to_owned());
    }
    check_visibility(asset_visibility)?;
    if let Some(policy) = header_policy {
        releases::headers::check_policy(policy)?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    limit: Option<i64>,
    cursor: Option<String>,
}

#[utoipa::path(get, path = "/api/v1/admin/apps", tag = "apps", responses((status = 200, description = "Paged apps", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn list(
    State(st): State<AccessState>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    if q.cursor.as_deref().is_some_and(|c| !valid_cursor(c)) {
        return Err(ApiError::validation("Invalid cursor."));
    }
    let limit = page_limit(q.limit);
    let items: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id', id, 'display_name', display_name, 'enabled', enabled,
                'asset_visibility', asset_visibility, 'header_policy', header_policy,
                'store_threads', store_threads,
                'active_release', active_release, 'release_version', release_version,
                'updated_at', updated_at)
           FROM apps WHERE ($1::text IS NULL OR id > $1) ORDER BY id LIMIT $2",
    )
    .bind(q.cursor)
    .bind(limit)
    .fetch_all(&st.kernel.db)
    .await?;
    let next = (items.len() as i64 == limit)
        .then(|| items.last().and_then(|v| v["id"].as_str().map(str::to_owned)))
        .flatten();
    Ok(Json(json!({ "items": items, "next_cursor": next })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewApp {
    id: String,
    display_name: String,
    #[serde(default = "default_visibility")]
    asset_visibility: String,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default)]
    store_threads: bool,
    #[serde(default)]
    header_policy: Map<String, Value>,
}

fn default_visibility() -> String {
    "protected".into()
}

fn default_enabled() -> bool {
    true
}

#[utoipa::path(post, path = "/api/v1/admin/apps", tag = "apps", request_body = serde_json::Value, responses((status = 201, description = "The created app", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn create(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    Body(app): Body<NewApp>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = Actor::Principal {
        id: actor.principal.id,
        request: ctx.id,
    };
    create_app(&st.kernel, actor, &app).await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": app.id }))))
}

/// Validate and insert one app, audited as `app.create`. The caller has authorized `actor`.
async fn create_app(k: &Kernel, actor: Actor, app: &NewApp) -> ApiResult<()> {
    let checked = validate_app_fields(
        &app.id,
        &app.display_name,
        &app.asset_visibility,
        Some(&app.header_policy),
    );
    if let Err(m) = checked {
        let audit_target = if is_valid_id(&app.id) {
            app.id.as_str()
        } else {
            "invalid"
        };
        let detail = json!({ "reason": "validation_failed" });
        audit::refused_by(&k.db, actor, "app.create", ("app", audit_target), detail).await;
        return Err(ApiError::validation(m));
    }
    let mut tx = k.db.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO apps (id, display_name, enabled, asset_visibility, header_policy, store_threads)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (id) DO NOTHING",
    )
    .bind(&app.id)
    .bind(app.display_name.trim())
    .bind(app.enabled)
    .bind(&app.asset_visibility)
    .bind(Value::Object(app.header_policy.clone()))
    .bind(app.store_threads)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        drop(tx);
        let detail = json!({ "reason": "exists" });
        audit::refused_by(&k.db, actor, "app.create", ("app", &app.id), detail).await;
        return Err(id_taken("An app", &app.id));
    }
    let detail = json!({
        "enabled": app.enabled,
        "asset_visibility": app.asset_visibility,
        "store_threads": app.store_threads,
    });
    audit::record(&mut *tx, actor.success("app.create", ("app", &app.id), detail)).await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppPatch {
    display_name: Option<String>,
    enabled: Option<bool>,
    asset_visibility: Option<String>,
    store_threads: Option<bool>,
    header_policy: Option<Map<String, Value>>,
}

#[utoipa::path(patch, path = "/api/v1/admin/apps/{app}", tag = "apps", params(("app" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "The updated app", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn update(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    PathArgs(app): PathArgs<String>,
    Body(patch): Body<AppPatch>,
) -> ApiResult<Json<Value>> {
    let actor = Actor::Principal {
        id: actor.principal.id,
        request: ctx.id,
    };
    update_app(&st.kernel, actor, &app, &patch).await?;
    Ok(Json(json!({ "id": app })))
}

/// Validate and apply one patch, audited as `app.update`. The caller has authorized `actor`.
async fn update_app(k: &Kernel, actor: Actor, app: &str, patch: &AppPatch) -> ApiResult<()> {
    if !is_valid_id(app) {
        let detail = json!({ "reason": "validation_failed" });
        audit::refused_by(&k.db, actor, "app.update", ("app", "invalid"), detail).await;
        return Err(ApiError::validation(ID_RULE));
    }
    let mut checked = Ok(());
    if let Some(n) = &patch.display_name
        && !is_valid_display_name(n)
    {
        checked = Err(DISPLAY_NAME_RULE.to_owned());
    }
    if let Some(v) = &patch.asset_visibility {
        checked = checked.and_then(|_| check_visibility(v));
    }
    if let Some(p) = &patch.header_policy {
        checked = checked.and_then(|_| releases::headers::check_policy(p));
    }
    if let Err(m) = checked {
        let detail = json!({ "reason": "validation_failed" });
        audit::refused_by(&k.db, actor, "app.update", ("app", app), detail).await;
        return Err(ApiError::validation(m));
    }
    let mut tx = k.db.begin().await?;
    let updated = sqlx::query(
        "UPDATE apps SET display_name = COALESCE($2, display_name),
                         enabled = COALESCE($3, enabled),
                         asset_visibility = COALESCE($4, asset_visibility),
                         header_policy = COALESCE($5, header_policy),
                         store_threads = COALESCE($6, store_threads),
                         threads_generation = CASE
                             WHEN store_threads AND $6 IS FALSE THEN threads_generation + 1
                             ELSE threads_generation
                         END,
                         updated_at = now()
          WHERE id = $1",
    )
    .bind(app)
    .bind(patch.display_name.as_deref().map(str::trim))
    .bind(patch.enabled)
    .bind(&patch.asset_visibility)
    .bind(patch.header_policy.clone().map(Value::Object))
    .bind(patch.store_threads)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(ApiError::new(Code::NotFound));
    }
    let changed: Vec<&str> = [
        patch.display_name.is_some().then_some("display_name"),
        patch.enabled.is_some().then_some("enabled"),
        patch.asset_visibility.is_some().then_some("asset_visibility"),
        patch.store_threads.is_some().then_some("store_threads"),
        patch.header_policy.is_some().then_some("header_policy"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let detail = json!({
        "changed": changed,
        "enabled": patch.enabled,
        "store_threads": patch.store_threads,
    });
    audit::record(&mut *tx, actor.success("app.update", ("app", app), detail)).await?;
    tx.commit().await?;
    Ok(())
}

/// `kurokeep app-ensure`: create the app if it is missing, otherwise set its display name,
/// visibility and (when given) header policy. Same validation and audit events as the admin
/// API, recorded as the CLI. Returns `"created"` or `"updated"`.
pub async fn ensure_app(
    k: &Kernel,
    id: &str,
    display_name: &str,
    asset_visibility: &str,
    header_policy: Option<Map<String, Value>>,
) -> ApiResult<&'static str> {
    if let Err(m) = validate_app_fields(id, display_name, asset_visibility, header_policy.as_ref()) {
        let audit_target = if is_valid_id(id) { id } else { "invalid" };
        let detail = json!({ "reason": "validation_failed" });
        audit::refused_by(&k.db, Actor::Cli, "app.ensure", ("app", audit_target), detail).await;
        return Err(ApiError::validation(m));
    }
    let has_policy = header_policy.is_some();
    let policy_json = header_policy.map(Value::Object);
    let mut tx = k.db.begin().await?;
    let inserted: bool = sqlx::query_scalar(
        "INSERT INTO apps (id, display_name, enabled, asset_visibility, header_policy, store_threads)
         VALUES ($1, $2, true, $3, COALESCE($4, '{}'::jsonb), false)
         ON CONFLICT (id) DO UPDATE
            SET display_name = EXCLUDED.display_name,
                asset_visibility = EXCLUDED.asset_visibility,
                header_policy = COALESCE($4, apps.header_policy),
                updated_at = now()
         RETURNING (xmax = 0)",
    )
    .bind(id)
    .bind(display_name.trim())
    .bind(asset_visibility)
    .bind(policy_json)
    .fetch_one(&mut *tx)
    .await?;
    let (action, detail) = if inserted {
        (
            "app.create",
            json!({
                "enabled": true,
                "asset_visibility": asset_visibility,
                "store_threads": false,
            }),
        )
    } else {
        let mut changed = vec!["display_name", "asset_visibility"];
        if has_policy {
            changed.push("header_policy");
        }
        (
            "app.update",
            json!({
                "changed": changed,
                "enabled": Value::Null,
                "store_threads": Value::Null,
            }),
        )
    };
    audit::record(&mut *tx, Actor::Cli.success(action, ("app", id), detail)).await?;
    tx.commit().await?;
    Ok(if inserted { "created" } else { "updated" })
}
