//! Operator app registry: create, list and update apps, including the response header policy.
//! Create and update are shared with the `app-ensure` CLI.

use axum::{Json, extract::State, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, Kernel, Params, PathArgs,
    audit::{self, Actor},
    context::{Operator, RequestCtx},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::AccessState;

/// Response headers an operator may set on an app. Anything else is rejected.
const ALLOWED_HEADERS: [&str; 8] = [
    "x-content-type-options",
    "content-security-policy",
    "strict-transport-security",
    "x-frame-options",
    "referrer-policy",
    "permissions-policy",
    "cross-origin-opener-policy",
    "cross-origin-resource-policy",
];
const MAX_HEADER_VALUE: usize = 4096;

pub(crate) fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    (2..=40).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn valid_display_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && name.chars().count() <= 100 && !name.chars().any(char::is_control)
}

fn check_visibility(v: &str) -> Result<(), String> {
    match v {
        "public" | "protected" => Ok(()),
        _ => Err("asset_visibility must be public or protected".into()),
    }
}

/// Header names must be allowed and lowercase; values printable ASCII and bounded.
fn check_header_policy(policy: &Map<String, Value>) -> Result<(), String> {
    for (name, value) in policy {
        if !ALLOWED_HEADERS.contains(&name.as_str()) {
            return Err(format!("header {name:?} is not allowed in header_policy"));
        }
        let Some(v) = value.as_str() else {
            return Err(format!("header {name} must be a string"));
        };
        if v.is_empty() || v.len() > MAX_HEADER_VALUE || !v.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            return Err(format!(
                "header {name} must be 1 to {MAX_HEADER_VALUE} printable ASCII characters"
            ));
        }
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
    let limit = page_limit(q.limit);
    let items: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id', id, 'display_name', display_name, 'enabled', enabled,
                'asset_visibility', asset_visibility, 'header_policy', header_policy,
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
    let checked = (if valid_id(&app.id) {
        Ok(())
    } else {
        Err("id must match ^[a-z][a-z0-9-]{1,39}$".to_owned())
    })
    .and_then(|_| {
        if valid_display_name(&app.display_name) {
            Ok(())
        } else {
            Err("display_name is invalid".into())
        }
    })
    .and_then(|_| check_visibility(&app.asset_visibility))
    .and_then(|_| check_header_policy(&app.header_policy));
    if let Err(m) = checked {
        let detail = json!({ "reason": "validation_failed" });
        audit::refused_by(&k.db, actor, "app.create", ("app", &app.id), detail).await;
        return Err(ApiError::validation(m));
    }
    let mut tx = k.db.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO apps (id, display_name, enabled, asset_visibility, header_policy)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (id) DO NOTHING",
    )
    .bind(&app.id)
    .bind(app.display_name.trim())
    .bind(app.enabled)
    .bind(&app.asset_visibility)
    .bind(Value::Object(app.header_policy.clone()))
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        drop(tx);
        let detail = json!({ "reason": "exists" });
        audit::refused_by(&k.db, actor, "app.create", ("app", &app.id), detail).await;
        return Err(ApiError::with_message(
            Code::Conflict,
            "An app with that id exists.",
        ));
    }
    let detail = json!({ "enabled": app.enabled, "asset_visibility": app.asset_visibility });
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
    let mut checked = Ok(());
    if let Some(n) = &patch.display_name
        && !valid_display_name(n)
    {
        checked = Err("display_name is invalid".to_owned());
    }
    if let Some(v) = &patch.asset_visibility {
        checked = checked.and_then(|_| check_visibility(v));
    }
    if let Some(p) = &patch.header_policy {
        checked = checked.and_then(|_| check_header_policy(p));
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
                         updated_at = now()
          WHERE id = $1",
    )
    .bind(app)
    .bind(patch.display_name.as_deref().map(str::trim))
    .bind(patch.enabled)
    .bind(&patch.asset_visibility)
    .bind(patch.header_policy.clone().map(Value::Object))
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(ApiError::new(Code::NotFound));
    }
    let changed: Vec<&str> = [
        patch.display_name.is_some().then_some("display_name"),
        patch.enabled.is_some().then_some("enabled"),
        patch.asset_visibility.is_some().then_some("asset_visibility"),
        patch.header_policy.is_some().then_some("header_policy"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let detail = json!({ "changed": changed, "enabled": patch.enabled });
    audit::record(&mut *tx, actor.success("app.update", ("app", app), detail)).await?;
    tx.commit().await?;
    Ok(())
}

/// `middleware app-ensure`: create the app if it is missing, otherwise set its display name,
/// visibility and (when given) header policy. Same validation and audit events as the admin
/// API, recorded as the CLI. Returns `"created"` or `"updated"`.
pub async fn ensure_app(
    k: &Kernel,
    id: &str,
    display_name: &str,
    asset_visibility: &str,
    header_policy: Option<Map<String, Value>>,
) -> ApiResult<&'static str> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM apps WHERE id = $1)")
        .bind(id)
        .fetch_one(&k.db)
        .await?;
    if !exists {
        let app = NewApp {
            id: id.to_owned(),
            display_name: display_name.to_owned(),
            asset_visibility: asset_visibility.to_owned(),
            enabled: default_enabled(),
            header_policy: header_policy.unwrap_or_default(),
        };
        create_app(k, Actor::Cli, &app).await?;
        return Ok("created");
    }
    let patch = AppPatch {
        display_name: Some(display_name.to_owned()),
        enabled: None,
        asset_visibility: Some(asset_visibility.to_owned()),
        header_policy,
    };
    update_app(k, Actor::Cli, id, &patch).await?;
    Ok("updated")
}
