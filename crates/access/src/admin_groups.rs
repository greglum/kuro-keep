//! Operator group management (`/api/v1/admin/groups*`): named groups and manual membership
//! assignments. Deleting a group or removing a member takes effect on the next request.

use axum::{Json, extract::State, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, Params, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    id::{check_display_name, id_taken, invalid_id, is_valid_id},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AccessState;

fn valid_cursor(c: &str) -> bool {
    c.len() <= 64 && c.bytes().all(|b| (0x21..0x7f).contains(&b))
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    limit: Option<i64>,
    cursor: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/groups",
    tag = "groups",
    responses(
        (status = 200, description = "Groups with member counts", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn list(
    State(st): State<AccessState>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    if q.cursor.as_deref().is_some_and(|c| !valid_cursor(c)) {
        return Err(ApiError::validation("Invalid cursor."));
    }
    let limit = page_limit(q.limit);
    let mut rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT g.id,
                jsonb_build_object(
                  'id', g.id,
                  'display_name', g.display_name,
                  'member_count', COUNT(m.principal_id),
                  'created_at', g.created_at
                )
           FROM groups g
           LEFT JOIN group_members m ON m.group_id = g.id
          WHERE ($1::text IS NULL OR g.id > $1)
          GROUP BY g.id, g.display_name, g.created_at
          ORDER BY g.id ASC
          LIMIT $2",
    )
    .bind(q.cursor)
    .bind(limit + 1)
    .fetch_all(&st.kernel.db)
    .await?;
    let has_more = rows.len() as i64 > limit;
    if has_more {
        rows.pop();
    }
    let next_cursor: Option<String> = has_more.then(|| rows.last().map(|r| r.0.clone())).flatten();
    let items: Vec<Value> = rows.into_iter().map(|r| r.1).collect();
    Ok(Json(json!({ "items": items, "next_cursor": next_cursor })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewGroup {
    id: String,
    display_name: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/groups",
    tag = "groups",
    request_body = serde_json::Value,
    responses(
        (status = 201, description = "Created group", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn create(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    Body(body): Body<NewGroup>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if !is_valid_id(&body.id) {
        return Err(invalid_id());
    }
    check_display_name(&body.display_name)?;
    let display_name = body.display_name.trim().to_owned();
    let mut tx = st.kernel.db.begin().await?;
    let row: Option<Value> = sqlx::query_scalar(
        "INSERT INTO groups (id, display_name, created_by)
         VALUES ($1, $2, $3)
         ON CONFLICT (id) DO NOTHING
         RETURNING jsonb_build_object(
             'id', id,
             'display_name', display_name,
             'member_count', 0,
             'created_at', created_at
         )",
    )
    .bind(&body.id)
    .bind(&display_name)
    .bind(actor.principal.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(created) = row else {
        return Err(id_taken("A group", &body.id));
    };
    audit::record(
        &mut *tx,
        Event::success(
            actor.principal.id,
            ctx.id,
            "group.create",
            ("group", &body.id),
            json!({ "display_name": display_name }),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(created)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchGroup {
    display_name: String,
}

#[utoipa::path(
    patch,
    path = "/api/v1/admin/groups/{id}",
    tag = "groups",
    params(("id" = String, Path)),
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "Updated group", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn update(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    PathArgs(id): PathArgs<String>,
    Body(body): Body<PatchGroup>,
) -> ApiResult<Json<Value>> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    check_display_name(&body.display_name)?;
    let display_name = body.display_name.trim().to_owned();
    let mut tx = st.kernel.db.begin().await?;
    let updated: Option<Value> = sqlx::query_scalar(
        "UPDATE groups SET display_name = $2 WHERE id = $1
         RETURNING jsonb_build_object('id', id, 'display_name', display_name, 'created_at', created_at)",
    )
    .bind(&id)
    .bind(&display_name)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = updated else {
        return Err(ApiError::new(Code::NotFound));
    };
    audit::record(
        &mut *tx,
        Event::success(
            actor.principal.id,
            ctx.id,
            "group.update",
            ("group", &id),
            json!({ "display_name": display_name }),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(row))
}

#[utoipa::path(
    delete,
    path = "/api/v1/admin/groups/{id}",
    tag = "groups",
    params(("id" = String, Path)),
    responses(
        (status = 204, description = "Deleted group"),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn remove(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<StatusCode> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    let mut tx = st.kernel.db.begin().await?;
    // Lock the parent group row first so foreign-key checks serialize concurrent grant and
    // member inserts behind this deletion. Then delete group_app_access before deleting the
    // group (which cascades to group_members), preserving the strict
    // groups -> group_app_access -> group_members lock order shared with
    // threads::guard::lock_app_access_in.
    let exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM groups WHERE id = $1 FOR UPDATE")
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
    if exists.is_none() {
        return Err(ApiError::new(Code::NotFound));
    }
    sqlx::query("DELETE FROM group_app_access WHERE group_id = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM groups WHERE id = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    audit::record(
        &mut *tx,
        Event::success(
            actor.principal.id,
            ctx.id,
            "group.delete",
            ("group", &id),
            json!({}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(crate) struct MemberListQuery {
    limit: Option<i64>,
    cursor: Option<Uuid>,
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/groups/{id}/members",
    tag = "groups",
    params(("id" = String, Path)),
    responses(
        (status = 200, description = "Members of a group", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn list_members(
    State(st): State<AccessState>,
    _op: Operator,
    PathArgs(id): PathArgs<String>,
    Params(q): Params<MemberListQuery>,
) -> ApiResult<Json<Value>> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM groups WHERE id = $1)")
        .bind(&id)
        .fetch_one(&st.kernel.db)
        .await?;
    if !exists {
        return Err(ApiError::new(Code::NotFound));
    }
    let limit = q.limit.unwrap_or(500).clamp(1, 500);
    let mut rows: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT m.principal_id,
                jsonb_build_object(
                  'group_id', m.group_id,
                  'principal_id', m.principal_id,
                  'issuer', p.issuer,
                  'subject', p.subject,
                  'display_name', p.display_name,
                  'source', m.source,
                  'added_at', m.added_at
                )
           FROM group_members m
           JOIN principals p ON p.id = m.principal_id
          WHERE m.group_id = $1
            AND ($2::uuid IS NULL OR m.principal_id > $2)
          ORDER BY m.principal_id ASC
          LIMIT $3",
    )
    .bind(&id)
    .bind(q.cursor)
    .bind(limit + 1)
    .fetch_all(&st.kernel.db)
    .await?;
    let has_more = rows.len() as i64 > limit;
    if has_more {
        rows.pop();
    }
    let next_cursor: Option<Uuid> = has_more.then(|| rows.last().map(|r| r.0)).flatten();
    let items: Vec<Value> = rows.into_iter().map(|r| r.1).collect();
    Ok(Json(json!({ "items": items, "next_cursor": next_cursor })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddMemberBody {
    principal_id: Uuid,
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/groups/{id}/members",
    tag = "groups",
    params(("id" = String, Path)),
    request_body = serde_json::Value,
    responses(
        (status = 201, description = "Added manual group member (`200 {created: false}` if already manual)", body = serde_json::Value),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn add_member(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    PathArgs(id): PathArgs<String>,
    Body(body): Body<AddMemberBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    let mut tx = st.kernel.db.begin().await?;
    let res: Result<Option<bool>, sqlx::Error> = sqlx::query_scalar(
        "INSERT INTO group_members (group_id, principal_id, source, added_by)
         VALUES ($1, $2, 'manual', $3)
         ON CONFLICT (group_id, principal_id) DO UPDATE
            SET source = 'manual', added_by = $3, added_at = now()
          WHERE group_members.source <> 'manual'
         RETURNING (xmax = 0)",
    )
    .bind(&id)
    .bind(body.principal_id)
    .bind(actor.principal.id)
    .fetch_optional(&mut *tx)
    .await;
    let row = match res {
        Ok(r) => r,
        Err(e)
            if e.as_database_error()
                .is_some_and(|d| d.is_foreign_key_violation()) =>
        {
            return Err(ApiError::with_message(
                Code::NotFound,
                "Group or principal not found.",
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let (created, changed, promoted) = match row {
        Some(true) => (true, true, false),
        Some(false) => (false, true, true),
        None => (false, false, false),
    };
    if changed {
        audit::record(
            &mut *tx,
            Event::success(
                actor.principal.id,
                ctx.id,
                "group_member.add",
                ("group", &id),
                json!({ "principal_id": body.principal_id, "promoted_from_oidc": promoted }),
            ),
        )
        .await?;
    }
    tx.commit().await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        Json(json!({
            "group_id": id,
            "principal_id": body.principal_id,
            "created": created,
            "changed": changed,
            "promoted_from_oidc": promoted,
        })),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/v1/admin/groups/{id}/members/{principal_id}",
    tag = "groups",
    params(("id" = String, Path), ("principal_id" = String, Path)),
    responses(
        (status = 204, description = "Removed member from group"),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)
    )
)]
pub(crate) async fn remove_member(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    PathArgs((id, principal_id)): PathArgs<(String, Uuid)>,
) -> ApiResult<StatusCode> {
    if !is_valid_id(&id) {
        return Err(invalid_id());
    }
    let mut tx = st.kernel.db.begin().await?;
    let n = sqlx::query("DELETE FROM group_members WHERE group_id = $1 AND principal_id = $2")
        .bind(&id)
        .bind(principal_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::new(Code::NotFound));
    }
    audit::record(
        &mut *tx,
        Event::success(
            actor.principal.id,
            ctx.id,
            "group_member.remove",
            ("group", &id),
            json!({ "principal_id": principal_id }),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
