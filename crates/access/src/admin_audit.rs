//! Operator audit reads, newest first, with keyset paging and simple filters.

use axum::{Json, extract::State};
use kernel::{ApiResult, Params, context::Operator, page_limit};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AccessState;

#[derive(Deserialize)]
pub(crate) struct AuditQuery {
    limit: Option<i64>,
    /// Opaque to clients: the id of the last event on the previous page.
    cursor: Option<i64>,
    action: Option<String>,
    target_kind: Option<String>,
    target_id: Option<String>,
    actor: Option<Uuid>,
    outcome: Option<String>,
}

#[utoipa::path(get, path = "/api/v1/admin/audit", tag = "audit", responses((status = 200, description = "Paged audit events", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn list(
    State(st): State<AccessState>,
    _op: Operator,
    Params(q): Params<AuditQuery>,
) -> ApiResult<Json<Value>> {
    let limit = page_limit(q.limit);
    let rows: Vec<(i64, Value)> = sqlx::query_as(
        "SELECT id, jsonb_build_object('id', id, 'at', at, 'actor', actor_principal, 'action', action,
                'target_kind', target_kind, 'target_id', target_id, 'outcome', outcome,
                'request_id', request_id, 'detail', detail)
           FROM audit_events
          WHERE ($1::bigint IS NULL OR id < $1)
            AND ($2::text IS NULL OR action = $2)
            AND ($3::text IS NULL OR target_kind = $3)
            AND ($4::text IS NULL OR target_id = $4)
            AND ($5::uuid IS NULL OR actor_principal = $5)
            AND ($6::text IS NULL OR outcome = $6)
          ORDER BY id DESC LIMIT $7",
    )
    .bind(q.cursor)
    .bind(q.action)
    .bind(q.target_kind)
    .bind(q.target_id)
    .bind(q.actor)
    .bind(q.outcome)
    .bind(limit)
    .fetch_all(&st.kernel.db)
    .await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.0.to_string()))
        .flatten();
    let items: Vec<Value> = rows.into_iter().map(|r| r.1).collect();
    Ok(Json(json!({ "items": items, "next_cursor": next })))
}
