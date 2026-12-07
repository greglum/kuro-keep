//! Audited, formula-safe CSV export of governed request metadata (`POST /api/v1/admin/requests/export`).
//!
//! Exports request and billing metadata only (never prompts, completions, SQL rows, or secrets).
//! Uses `POST` so management CSRF, Origin, and `Sec-Fetch-Site` protections apply to every export.
//! Rows stream from Postgres into a bounded 4 MiB CSV buffer so exports cannot exhaust gateway memory.

use axum::{extract::State as AxState, response::Response};
use futures::TryStreamExt;
use kernel::{
    ApiError, ApiResult, Body,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    csv::{CsvWriter, MAX_EXPORT_BYTES, csv_response},
    id::{invalid_id, is_valid_id},
    optional_sql as optional,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    admin_ledger::{REQUEST_RESOURCE_RULE, is_valid_request_resource},
    state::State,
};

const DEFAULT_DAYS: i64 = 30;
const MAX_DAYS: i64 = 90;
const DEFAULT_LIMIT: i64 = 1000;
const MAX_LIMIT: i64 = 5000;

pub(crate) fn is_valid_outcome(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportRequestsBody {
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub resource: Option<String>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub days: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct ExportRow {
    id: Uuid,
    started_at: String,
    app_id: String,
    release: Option<String>,
    principal_id: Uuid,
    api_key_prefix: Option<String>,
    resource_id: String,
    resource_revision: Option<i32>,
    operation: String,
    outcome: String,
    duration_ms: Option<i64>,
    billing_state: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cost_micros: Option<i64>,
    native_finish_reason: Option<String>,
}

/// `POST /api/v1/admin/requests/export`: download bounded request metadata as RFC 4180 CSV.
#[utoipa::path(post, path = "/api/v1/admin/requests/export", tag = "ledger", request_body = serde_json::Value, responses((status = 200, description = "RFC 4180 CSV of governed request metadata", content_type = "text/csv", body = String), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn export_requests(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    Body(b): Body<ExportRequestsBody>,
) -> ApiResult<Response> {
    if let Some(app) = b.app.as_deref()
        && !is_valid_id(app)
    {
        return Err(invalid_id().field("/app"));
    }
    if let Some(res) = b.resource.as_deref()
        && !is_valid_request_resource(res)
    {
        return Err(ApiError::validation(REQUEST_RESOURCE_RULE).field("/resource"));
    }
    if let Some(outcome) = b.outcome.as_deref()
        && !is_valid_outcome(outcome)
    {
        return Err(
            ApiError::validation("outcome must be 1-64 lowercase letters, digits, or underscores.")
                .field("/outcome"),
        );
    }
    let days = b.days.unwrap_or(DEFAULT_DAYS);
    if !(1..=MAX_DAYS).contains(&days) {
        return Err(ApiError::validation(format!("days must be between 1 and {MAX_DAYS}.")).field("/days"));
    }
    let limit = b.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(
            ApiError::validation(format!("limit must be between 1 and {MAX_LIMIT}.")).field("/limit"),
        );
    }

    let sql = format!(
        "SELECT q.id,
                to_char(q.started_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS started_at,
                left(q.app_id, 256) AS app_id,
                left(q.release, 256) AS release,
                q.principal_id,
                left(k.key_prefix, 64) AS api_key_prefix,
                left(q.resource_id, 256) AS resource_id,
                q.resource_revision,
                left(q.operation, 128) AS operation,
                left(q.outcome, 128) AS outcome,
                q.duration_ms,
                left(p.state, 64) AS billing_state,
                p.input_tokens,
                p.output_tokens,
                p.cost_micros,
                left(q.native_finish_reason, 128) AS native_finish_reason
           FROM resource_requests q
           LEFT JOIN paid_operations p ON p.request_id = q.id
           LEFT JOIN api_keys k ON k.id = q.api_key_id
          WHERE q.started_at >= now() - ($1::bigint * interval '1 day')
            AND {} AND {} AND {}
          ORDER BY q.id DESC
          LIMIT $5",
        optional(b.app.is_some(), "q.app_id = $2", "$2::text IS NULL"),
        optional(b.resource.is_some(), "q.resource_id = $3", "$3::text IS NULL"),
        optional(b.outcome.is_some(), "q.outcome = $4", "$4::text IS NULL"),
    );

    let mut csv = CsvWriter::with_capacity(4096);
    csv.header(&[
        "id",
        "started_at",
        "app_id",
        "release",
        "principal_id",
        "api_key_prefix",
        "resource_id",
        "resource_revision",
        "operation",
        "outcome",
        "duration_ms",
        "billing_state",
        "input_tokens",
        "output_tokens",
        "cost_micros",
        "native_finish_reason",
    ]);
    let mut row_buf = CsvWriter::with_capacity(256);
    let mut rows_written: usize = 0;
    let mut truncated = false;

    {
        let mut stream = sqlx::query_as::<_, ExportRow>(sqlx::AssertSqlSafe(sql))
            .persistent(false)
            .bind(days)
            .bind(&b.app)
            .bind(&b.resource)
            .bind(&b.outcome)
            .bind(limit + 1)
            .fetch(&state.kernel.db);

        while let Some(r) = stream.try_next().await? {
            if rows_written as i64 >= limit {
                truncated = true;
                break;
            }
            row_buf.clear();
            let id = r.id.to_string();
            let principal = r.principal_id.to_string();
            row_buf.cell(&id);
            row_buf.cell(&r.started_at);
            row_buf.cell(&r.app_id);
            row_buf.opt_cell(r.release.as_deref());
            row_buf.cell(&principal);
            row_buf.opt_cell(r.api_key_prefix.as_deref());
            row_buf.cell(&r.resource_id);
            row_buf.opt_int(r.resource_revision.map(i64::from));
            row_buf.cell(&r.operation);
            row_buf.cell(&r.outcome);
            row_buf.opt_int(r.duration_ms);
            row_buf.opt_cell(r.billing_state.as_deref());
            row_buf.opt_int(r.input_tokens);
            row_buf.opt_int(r.output_tokens);
            row_buf.opt_int(r.cost_micros);
            row_buf.opt_cell(r.native_finish_reason.as_deref());
            row_buf.row_end();

            if !csv.try_push_row(&row_buf, MAX_EXPORT_BYTES) {
                truncated = true;
                break;
            }
            rows_written += 1;
        }
    }

    let has_other_filters = b.resource.is_some() || b.outcome.is_some();
    let (target_kind, target_id, scope) = match b.app.as_deref() {
        Some(app) => ("app", app, "app"),
        None if has_other_filters => ("requests", "*", "filtered"),
        None => ("requests", "*", "all"),
    };
    let bytes = csv.len();
    audit::record(
        &state.kernel.db,
        Event::success(
            op.principal.id,
            ctx.id,
            "requests.export",
            (target_kind, target_id),
            json!({
                "scope": scope,
                "app_id": b.app,
                "filters": {
                    "app": b.app,
                    "resource": b.resource,
                    "outcome": b.outcome,
                },
                "days": days,
                "limit": limit,
                "rows": rows_written,
                "bytes": bytes,
                "truncated": truncated,
            }),
        ),
    )
    .await?;

    Ok(csv_response("kurokeep-requests.csv", csv.finish(), truncated))
}
