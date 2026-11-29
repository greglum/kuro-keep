//! Operator grant administration (`/api/v1/admin/grants`) for all six grant types.
//! Revocation deletes the row, so the next `kernel::authz::authorize` call fails.

use axum::{Json, extract::State, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, Params,
    audit::{self, Event},
    context::{Operator, RequestCtx},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AccessState,
    grant_spec::{Grant, GrantSpec, ListQuery, ListSpec},
};

/// Apply one grant change in a transaction with its audit event.
async fn change(
    st: &AccessState,
    ctx: &RequestCtx,
    actor: Uuid,
    spec: &GrantSpec,
    insert: bool,
) -> ApiResult<bool> {
    let action = if insert { "grant.create" } else { "grant.delete" };
    // Audited outside the transaction, which a refusal drops.
    let refused = async |kind: &str, reason: &str| {
        let detail = json!({ "reason": reason });
        audit::refused(&st.kernel.db, actor, ctx.id, action, ("grant", kind), detail).await;
    };
    let grant = match Grant::parse(spec) {
        Ok(g) => g,
        Err(m) => {
            refused(&spec.kind, "validation_failed").await;
            return Err(ApiError::validation(m));
        }
    };
    let mut tx = st.kernel.db.begin().await?;
    if insert && let Some((resource, op)) = grant.resource() {
        let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM resources WHERE id = $1")
            .bind(resource)
            .fetch_optional(&mut *tx)
            .await?;
        let refusal = match kind {
            None => Some(ApiError::with_message(Code::NotFound, "Resource not found.")),
            Some(k) if k != op.kind() => Some(ApiError::validation(format!(
                "operation {} does not apply to a {k} resource",
                op.as_str()
            ))),
            Some(_) => None,
        };
        if let Some(err) = refusal {
            drop(tx);
            refused(grant.type_name(), err.code.as_str()).await;
            return Err(err);
        }
    }
    let result = grant.query(insert, actor).execute(&mut *tx).await;
    let affected = match result {
        Ok(r) => r.rows_affected(),
        Err(e)
            if e.as_database_error()
                .is_some_and(|d| d.is_foreign_key_violation()) =>
        {
            drop(tx);
            refused(grant.type_name(), "not_found").await;
            return Err(ApiError::with_message(
                Code::NotFound,
                "Principal, group, app or resource not found.",
            ));
        }
        Err(e) => return Err(e.into()),
    };
    if !insert && affected == 0 {
        drop(tx);
        refused(grant.type_name(), "not_found").await;
        return Err(ApiError::with_message(Code::NotFound, "No such grant."));
    }
    let mut detail = grant.describe();
    detail["changed"] = json!(affected > 0);
    let event = Event::success(actor, ctx.id, action, ("grant", grant.type_name()), detail);
    audit::record(&mut *tx, event).await?;
    tx.commit().await?;
    Ok(affected > 0)
}

#[utoipa::path(post, path = "/api/v1/admin/grants", tag = "grants", request_body = serde_json::Value, responses((status = 201, description = "Created (`200 {created: false}` when it existed)", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn create(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    Body(spec): Body<GrantSpec>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let created = change(&st, &ctx, actor.principal.id, &spec, true).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(json!({ "created": created }))))
}

#[utoipa::path(delete, path = "/api/v1/admin/grants", tag = "grants", request_body = serde_json::Value, responses((status = 204, description = "Removed"), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn remove(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    Body(spec): Body<GrantSpec>,
) -> ApiResult<StatusCode> {
    change(&st, &ctx, actor.principal.id, &spec, false).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, path = "/api/v1/admin/grants", tag = "grants", responses((status = 200, description = "Paged grants of one type", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn list(
    State(st): State<AccessState>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    let spec = ListSpec::parse(q)?;
    let items: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(spec.sql.as_str()))
        .bind(spec.principal_id)
        .bind(&spec.group_id)
        .bind(&spec.app_id)
        .bind(&spec.resource_id)
        .bind(spec.offset)
        .bind(spec.limit)
        .fetch_all(&st.kernel.db)
        .await?;
    let next = spec.next_cursor(items.len());
    Ok(Json(json!({ "items": items, "next_cursor": next })))
}
