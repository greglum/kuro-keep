//! Operator audit reads and formula-safe CSV exports, newest first, with keyset paging and
//! simple filters.

use axum::{Json, extract::State, response::Response};
use kernel::{
    ApiError, ApiResult, Body, Params,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    csv::{CsvWriter, MAX_EXPORT_BYTES, csv_response},
    optional_sql as optional, page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AccessState;

const DEFAULT_EXPORT_DAYS: i64 = 30;
const MAX_EXPORT_DAYS: i64 = 90;
const DEFAULT_EXPORT_LIMIT: i64 = 1000;
const MAX_EXPORT_LIMIT: i64 = 5000;
const EXPORT_BATCH_SIZE: i64 = 250;
const MAX_DETAIL_CHARS: i32 = 2048;

fn valid_filter_token(s: &str, max_chars: usize) -> bool {
    let len = s.chars().count();
    (1..=max_chars).contains(&len) && !s.chars().any(char::is_control)
}

fn bound_receipt_filter(v: Option<&str>, max_chars: usize) -> Option<String> {
    const SUFFIX: &str = "...[truncated]";
    v.map(|s| {
        if s.chars().count() <= max_chars {
            s.to_owned()
        } else {
            let keep = max_chars.saturating_sub(SUFFIX.len());
            let prefix: String = s.chars().take(keep).collect();
            format!("{prefix}{SUFFIX}")
        }
    })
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
    if let Some(action) = q.action.as_deref()
        && !valid_filter_token(action, 128)
    {
        return Err(ApiError::validation("action must be 1-128 printable characters.").field("action"));
    }
    if let Some(kind) = q.target_kind.as_deref()
        && !valid_filter_token(kind, 64)
    {
        return Err(
            ApiError::validation("target_kind must be 1-64 printable characters.").field("target_kind"),
        );
    }
    if let Some(outcome) = q.outcome.as_deref()
        && !matches!(outcome, "success" | "refused")
    {
        return Err(ApiError::validation("outcome must be success or refused.").field("outcome"));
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuditExportBody {
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    target_kind: Option<String>,
    #[serde(default)]
    target_id: Option<String>,
    #[serde(default)]
    actor: Option<Uuid>,
    #[serde(default)]
    outcome: Option<String>,
}

#[derive(sqlx::FromRow)]
struct AuditExportRow {
    id: i64,
    at: String,
    actor: Option<Uuid>,
    action: String,
    target_kind: String,
    target_id: String,
    outcome: String,
    request_id: Option<Uuid>,
    detail: String,
}

/// `POST /api/v1/admin/audit/export`: download bounded audit events as formula-safe RFC 4180 CSV.
#[utoipa::path(post, path = "/api/v1/admin/audit/export", tag = "audit", request_body = serde_json::Value, responses((status = 200, description = "RFC 4180 CSV of audit events", content_type = "text/csv", body = String), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn export(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(op): Operator,
    Body(b): Body<AuditExportBody>,
) -> ApiResult<Response> {
    if b.target_id.is_some() && b.target_kind.is_none() {
        return Err(ApiError::validation("target_id needs target_kind").field("/target_kind"));
    }
    if let Some(action) = b.action.as_deref()
        && !valid_filter_token(action, 128)
    {
        return Err(ApiError::validation("action must be 1-128 printable characters.").field("/action"));
    }
    if let Some(kind) = b.target_kind.as_deref()
        && !valid_filter_token(kind, 64)
    {
        return Err(
            ApiError::validation("target_kind must be 1-64 printable characters.").field("/target_kind"),
        );
    }
    let days = b.days.unwrap_or(DEFAULT_EXPORT_DAYS);
    if !(1..=MAX_EXPORT_DAYS).contains(&days) {
        return Err(
            ApiError::validation(format!("days must be between 1 and {MAX_EXPORT_DAYS}.")).field("/days"),
        );
    }
    let limit = b.limit.unwrap_or(DEFAULT_EXPORT_LIMIT);
    if !(1..=MAX_EXPORT_LIMIT).contains(&limit) {
        return Err(
            ApiError::validation(format!("limit must be between 1 and {MAX_EXPORT_LIMIT}.")).field("/limit"),
        );
    }
    if let Some(outcome) = b.outcome.as_deref()
        && !matches!(outcome, "success" | "refused")
    {
        return Err(ApiError::validation("outcome must be success or refused.").field("/outcome"));
    }

    let mut csv = CsvWriter::with_capacity(4096);
    csv.header(&[
        "id",
        "at",
        "actor_principal",
        "action",
        "target_kind",
        "target_id",
        "outcome",
        "request_id",
        "detail",
    ]);
    let mut row_buf = CsvWriter::with_capacity(512);
    let mut rows_written: usize = 0;
    let mut truncated = false;
    let mut cursor: Option<i64> = None;

    // Fetch in bounded keyset batches with SQL-side detail/target truncation so oversized
    // audit rows cannot exhaust gateway memory before the 4 MiB CSV cap applies.
    let cutoff: time::OffsetDateTime = sqlx::query_scalar("SELECT now() - ($1::bigint * interval '1 day')")
        .bind(days)
        .fetch_one(&st.kernel.db)
        .await?;

    loop {
        let remaining = limit.saturating_sub(rows_written as i64);
        let batch_limit = remaining.min(EXPORT_BATCH_SIZE) + 1;
        let sql = format!(
            "SELECT id,
                    to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS at,
                    actor_principal AS actor,
                    left(action, 256) AS action,
                    left(target_kind, 256) AS target_kind,
                    left(target_id, 512) AS target_id,
                    outcome,
                    request_id,
                    CASE WHEN char_length(detail::text) > $9
                         THEN left(detail::text, $9) || '...[truncated]'
                         ELSE detail::text
                    END AS detail
               FROM audit_events
              WHERE at >= $1
                AND {} AND {} AND {} AND {} AND {} AND {}
              ORDER BY id DESC
              LIMIT $8",
            optional(cursor.is_some(), "id < $2", "$2::bigint IS NULL"),
            optional(b.action.is_some(), "action = $3", "$3::text IS NULL"),
            optional(b.target_kind.is_some(), "target_kind = $4", "$4::text IS NULL"),
            optional(b.target_id.is_some(), "target_id = $5", "$5::text IS NULL"),
            optional(b.actor.is_some(), "actor_principal = $6", "$6::uuid IS NULL"),
            optional(b.outcome.is_some(), "outcome = $7", "$7::text IS NULL"),
        );

        let rows: Vec<AuditExportRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .persistent(false)
            .bind(cutoff)
            .bind(cursor)
            .bind(&b.action)
            .bind(&b.target_kind)
            .bind(&b.target_id)
            .bind(b.actor)
            .bind(&b.outcome)
            .bind(batch_limit)
            .bind(MAX_DETAIL_CHARS)
            .fetch_all(&st.kernel.db)
            .await?;

        if rows.is_empty() {
            break;
        }
        let fetched = rows.len() as i64;
        for r in rows {
            if rows_written as i64 >= limit {
                truncated = true;
                break;
            }
            cursor = Some(r.id);
            row_buf.clear();
            let actor = r.actor.map(|u| u.to_string());
            let req_id = r.request_id.map(|u| u.to_string());
            row_buf.int(r.id);
            row_buf.cell(&r.at);
            row_buf.opt_cell(actor.as_deref());
            row_buf.cell(&r.action);
            row_buf.cell(&r.target_kind);
            row_buf.cell(&r.target_id);
            row_buf.cell(&r.outcome);
            row_buf.opt_cell(req_id.as_deref());
            row_buf.cell(&r.detail);
            row_buf.row_end();

            if !csv.try_push_row(&row_buf, MAX_EXPORT_BYTES) {
                truncated = true;
                break;
            }
            rows_written += 1;
        }
        if truncated || fetched < batch_limit {
            break;
        }
    }

    let bytes = csv.len();
    let has_filters = b.action.is_some()
        || b.target_kind.is_some()
        || b.target_id.is_some()
        || b.actor.is_some()
        || b.outcome.is_some();
    let scope = if has_filters { "filtered" } else { "all" };
    audit::record(
        &st.kernel.db,
        Event::success(
            op.principal.id,
            ctx.id,
            "audit.export",
            ("audit", "events"),
            json!({
                "scope": scope,
                "days": days,
                "limit": limit,
                "rows": rows_written,
                "bytes": bytes,
                "truncated": truncated,
                "filters": {
                    "action": b.action,
                    "target_kind": b.target_kind,
                    "target_id": bound_receipt_filter(b.target_id.as_deref(), 256),
                    "actor": b.actor,
                    "outcome": b.outcome,
                },
            }),
        ),
    )
    .await?;

    Ok(csv_response("kurogate-audit.csv", csv.finish(), truncated))
}
