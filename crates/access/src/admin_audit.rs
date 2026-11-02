//! Operator audit reads, newest first, with keyset paging and simple filters.

use axum::{Json, extract::State};
use kernel::{ApiError, ApiResult, Params, context::Operator, page_limit};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AccessState;

/// One optional filter as its own statement text: `present` when the caller sent it, otherwise a
/// clause that only types the unused parameter. A shared `$n IS NULL OR ...` form lets a cached
/// generic plan ignore the filter's index (a scan of every event for one filter's page). The
/// same helper as `resources::admin_ledger`'s, copied: the crates share no module for it.
/// The list also runs unprepared (`persistent(false)`), so each call is planned for its values:
/// a generic plan guesses a filter matches 1/n of the table and walks the primary key, which
/// reads every event when the value is rare.
fn optional(sent: bool, present: &'static str, absent: &'static str) -> &'static str {
    if sent { present } else { absent }
}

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
    // The only index on target_id leads with target_kind (`audit_events_target`); alone it would
    // read every event in the retention window.
    if q.target_id.is_some() && q.target_kind.is_none() {
        return Err(ApiError::validation("target_id needs target_kind"));
    }
    let limit = page_limit(q.limit);
    let sql = format!(
        "SELECT id, jsonb_build_object('id', id, 'at', at, 'actor', actor_principal, 'action', action,
                'target_kind', target_kind, 'target_id', target_id, 'outcome', outcome,
                'request_id', request_id, 'detail', detail)
           FROM audit_events
          WHERE {} AND {} AND {} AND {} AND {} AND {}
          ORDER BY id DESC LIMIT $7",
        optional(q.cursor.is_some(), "id < $1", "$1::bigint IS NULL"),
        optional(q.action.is_some(), "action = $2", "$2::text IS NULL"),
        optional(q.target_kind.is_some(), "target_kind = $3", "$3::text IS NULL"),
        optional(q.target_id.is_some(), "target_id = $4", "$4::text IS NULL"),
        optional(q.actor.is_some(), "actor_principal = $5", "$5::uuid IS NULL"),
        optional(q.outcome.is_some(), "outcome = $6", "$6::text IS NULL"),
    );
    let rows: Vec<(i64, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .persistent(false)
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
