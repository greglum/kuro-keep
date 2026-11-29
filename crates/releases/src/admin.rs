//! Release list, activation (compare-and-set on `release_version`) and retirement. Operators or
//! the app's publishers, on a management session; activation is also reachable from the CLI.
//! Activation and retirement lock the app row so a release cannot be retired while it is being
//! activated.

use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRequest, Request, State},
};
use kernel::{
    ApiError, ApiResult, Body, Code, Kernel, Params, PathArgs,
    audit::{self, Actor, Event},
    context::{ManagementSession, RequestCtx},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Shared, db};

#[derive(Deserialize)]
pub struct ListQuery {
    limit: Option<i64>,
    cursor: Option<Uuid>,
}

type ReleaseRow = (
    Uuid,
    Option<String>,
    String,
    Option<String>,
    Option<i32>,
    Option<i64>,
    Option<Uuid>,
    OffsetDateTime,
    Option<OffsetDateTime>,
    Option<OffsetDateTime>,
    Option<OffsetDateTime>,
);

async fn authorize(st: &Shared, ctx: &RequestCtx, s: &ManagementSession, app: &str) -> ApiResult<()> {
    if db::can_publish(&st.kernel, s.0.principal.id, app).await? {
        Ok(())
    } else {
        Err(ctx.err(Code::Forbidden))
    }
}

#[utoipa::path(get, path = "/api/v1/admin/apps/{app}/releases", tag = "releases", params(("app" = String, Path)), responses((status = 200, description = "Active release and paged uploads", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    State(st): State<Arc<Shared>>,
    ctx: RequestCtx,
    session: ManagementSession,
    PathArgs(app): PathArgs<String>,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    authorize(&st, &ctx, &session, &app).await?;
    let head: Option<(Option<String>, i64)> =
        sqlx::query_as("SELECT active_release, release_version FROM apps WHERE id = $1")
            .bind(&app)
            .fetch_optional(&st.kernel.db)
            .await?;
    let Some((active, version)) = head else {
        return Err(ctx.err(Code::NotFound));
    };
    let limit = page_limit(q.limit);
    let rows: Vec<ReleaseRow> = sqlx::query_as(
        "SELECT upload_id, release_id, state, reason, file_count, unpacked_bytes, uploaded_by,
                created_at, validated_at, retired_at, last_activated_at
           FROM releases WHERE app_id = $1 AND ($2::uuid IS NULL OR upload_id < $2)
          ORDER BY upload_id DESC LIMIT $3",
    )
    .bind(&app)
    .bind(q.cursor)
    .bind(limit)
    .fetch_all(&st.kernel.db)
    .await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.0))
        .flatten();
    let items: Vec<Value> = rows
        .into_iter()
        .map(
            |(id, release, state, reason, files, bytes, by, created, validated, retired, last_activated)| {
                let is_active = release.is_some() && release == active && state == "validated";
                json!({
                    "upload_id": id,
                    "release": release,
                    "state": state,
                    "active": is_active,
                    "reason": reason,
                    "file_count": files,
                    "unpacked_bytes": bytes,
                    "uploaded_by": by,
                    "created_at": created.unix_timestamp(),
                    "validated_at": validated.map(|t| t.unix_timestamp()),
                    "retired_at": retired.map(|t| t.unix_timestamp()),
                    // When the active release was last made active; null on every other item.
                    "active_since": last_activated.filter(|_| is_active).map(|t| t.unix_timestamp()),
                })
            },
        )
        .collect();
    Ok(Json(json!({
        "active_release": active,
        "release_version": version,
        "items": items,
        "next_cursor": next,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Activate {
    release: String,
    expected_version: i64,
}

#[utoipa::path(post, path = "/api/v1/admin/apps/{app}/activate", tag = "releases", params(("app" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "The active release and version", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn activate(
    State(st): State<Arc<Shared>>,
    ctx: RequestCtx,
    session: ManagementSession,
    PathArgs(app): PathArgs<String>,
    req: Request,
) -> ApiResult<Json<Value>> {
    // Authorize before reading the body, so a caller who may not publish cannot hold a request
    // open by sending it slowly.
    authorize(&st, &ctx, &session, &app).await?;
    let Body(body) = Body::<Activate>::from_request(req, &()).await?;
    let actor = Actor::Principal {
        id: session.0.principal.id,
        request: ctx.id,
    };
    let new_version = activate_release(&st.kernel, actor, &app, &body.release, body.expected_version).await?;
    Ok(Json(
        json!({"app": app, "active_release": body.release, "release_version": new_version}),
    ))
}

fn audit_release_id(release: &str) -> String {
    if crate::manifest::valid_release_id(release) {
        release.to_owned()
    } else {
        release.chars().filter(|c| !c.is_control()).take(64).collect()
    }
}

/// Compare-and-set activation, shared by the route and the `release-activate` CLI. The caller
/// has already authorized `actor`. Returns the new `release_version`.
pub(crate) async fn activate_release(
    k: &Kernel,
    actor: Actor,
    app: &str,
    release: &str,
    expected_version: i64,
) -> ApiResult<i64> {
    let mut tx = k.db.begin().await?;
    let head: Option<(Option<String>, i64)> =
        sqlx::query_as("SELECT active_release, release_version FROM apps WHERE id = $1 FOR UPDATE")
            .bind(app)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((previous, version)) = head else {
        return Err(ApiError::new(Code::NotFound));
    };
    let state: Option<String> = if crate::manifest::valid_release_id(release) {
        sqlx::query_scalar(
            "SELECT state FROM releases WHERE app_id = $1 AND release_id = $2 AND state <> 'rejected'",
        )
        .bind(app)
        .bind(release)
        .fetch_optional(&mut *tx)
        .await?
    } else {
        None
    };
    let refused = match state.as_deref() {
        None => Some(ApiError::new(Code::NotFound)),
        Some("validated") if version != expected_version => Some(ApiError::new(Code::Conflict)),
        Some("validated") => None,
        Some(_) => Some(ApiError::validation("Only a validated release can be activated.")),
    };
    if let Some(err) = refused {
        drop(tx);
        let detail = json!({
            "release": audit_release_id(release),
            "expected_version": expected_version,
            "reason": err.code.as_str(),
        });
        audit::refused_by(&k.db, actor, "release.activate", ("app", app), detail).await;
        return Err(err);
    }
    let new_version: i64 = sqlx::query_scalar(
        "UPDATE apps SET active_release = $2, release_version = release_version + 1, updated_at = now()
          WHERE id = $1 AND release_version = $3 RETURNING release_version",
    )
    .bind(app)
    .bind(release)
    .bind(expected_version)
    .fetch_one(&mut *tx)
    .await?;
    // Once activated, a release's pinned files may serve on the app origin for good (until
    // retired), so pages loaded from it keep working after a later activation. `activated_at`
    // keeps that first activation; `last_activated_at` moves on every one, rollbacks included.
    sqlx::query(
        "UPDATE releases SET activated_at = coalesce(activated_at, now()), last_activated_at = now()
          WHERE app_id = $1 AND release_id = $2 AND state = 'validated'",
    )
    .bind(app)
    .bind(release)
    .execute(&mut *tx)
    .await?;
    let detail = json!({"release": release, "previous": previous, "release_version": new_version});
    audit::record(&mut *tx, actor.success("release.activate", ("app", app), detail)).await?;
    tx.commit().await?;
    Ok(new_version)
}

/// The app's active release, `release_version` and visibility, for the CLI.
pub(crate) async fn app_head(k: &Kernel, app: &str) -> ApiResult<Value> {
    let head: Option<(Option<String>, i64, String)> =
        sqlx::query_as("SELECT active_release, release_version, asset_visibility FROM apps WHERE id = $1")
            .bind(app)
            .fetch_optional(&k.db)
            .await?;
    let Some((active, version, visibility)) = head else {
        return Err(ApiError::new(Code::NotFound));
    };
    Ok(json!({
        "app": app,
        "active_release": active,
        "release_version": version,
        "asset_visibility": visibility,
    }))
}

#[utoipa::path(post, path = "/api/v1/admin/apps/{app}/releases/{release}/retire", tag = "releases", params(("app" = String, Path), ("release" = String, Path)), responses((status = 200, description = "The retired release", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn retire(
    State(st): State<Arc<Shared>>,
    ctx: RequestCtx,
    session: ManagementSession,
    PathArgs((app, release)): PathArgs<(String, String)>,
) -> ApiResult<Json<Value>> {
    authorize(&st, &ctx, &session, &app).await?;
    if !crate::manifest::valid_release_id(&release) {
        return Err(ctx.err(Code::NotFound));
    }
    let actor = session.0.principal.id;
    let mut tx = st.kernel.db.begin().await?;
    let active: Option<Option<String>> =
        sqlx::query_scalar("SELECT active_release FROM apps WHERE id = $1 FOR UPDATE")
            .bind(&app)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(active) = active else {
        return Err(ctx.err(Code::NotFound));
    };
    if active.as_deref() == Some(release.as_str()) {
        drop(tx);
        let detail = json!({"release": release, "reason": "active"});
        audit::refused(
            &st.kernel.db,
            actor,
            ctx.id,
            "release.retire",
            ("app", &app),
            detail,
        )
        .await;
        return Err(ApiError::with_message(
            Code::Conflict,
            "The active release cannot be retired.",
        ));
    }
    let done = sqlx::query(
        "UPDATE releases SET state = 'retired', retired_at = now()
          WHERE app_id = $1 AND release_id = $2 AND state = 'validated'",
    )
    .bind(&app)
    .bind(&release)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Err(ctx.err(Code::NotFound));
    }
    audit::record(
        &mut *tx,
        Event::success(
            actor,
            ctx.id,
            "release.retire",
            ("app", &app),
            json!({"release": release}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({"app": app, "release": release, "state": "retired"})))
}

#[cfg(test)]
mod tests {
    use super::audit_release_id;

    #[test]
    fn audit_release_id_keeps_valid_and_bounds_invalid() {
        assert_eq!(audit_release_id("v1.2.3-rc_1"), "v1.2.3-rc_1");

        let huge = "a".repeat(10_000);
        let bounded = audit_release_id(&huge);
        assert_eq!(bounded.len(), 64);
        assert_eq!(bounded, "a".repeat(64));

        assert_eq!(audit_release_id("v1\0\n\x1b"), "v1");
    }
}
