//! App-origin routes under `/_mw/api/v1`: discovery, named SQL reads, the caller's own
//! request status and the app's period usage. Model and vector routes live in their modules.

mod app_info;

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult, Code, PathArgs,
    authz::Operation,
    context::{AppSession, RequestCtx},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    config::ResourceConfig,
    ledger,
    requests::{self, Ask},
    sql,
    state::{Client, State},
    telemetry::record::SpanScope,
};

pub use app_info::*;

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SqlBody {
    #[serde(default)]
    params: Map<String, Value>,
}

#[utoipa::path(post, path = "/_mw/api/v1/sql/{resource}/{operation}", tag = "sql", params(("resource" = String, Path), ("operation" = String, Path)), request_body = SqlBody, responses((status = 200, description = "Columns and rows", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn sql(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs((resource, operation)): PathArgs<(String, String)>,
    body: Bytes,
) -> Response {
    let ask = Ask::for_app_session(&ctx, &app, &resource, Operation::SqlQuery);
    let parsed: SqlBody = match crate::body::parse_plain(&body, "sql") {
        Ok(b) => b,
        Err(e) => {
            return requests::refused(&state.kernel.db, &state.metrics, &ask, e)
                .await
                .into_response();
        }
    };
    let admitted = match requests::admit(&state.kernel.db, &state.metrics, &ask).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    // Closes the row if the client leaves (or the request timeout cuts) mid-query.
    let row = requests::OpenRow::new(&state, ctx.id);
    let result = run_sql(&state, &ctx, &admitted, &operation, &parsed.params).await;
    row.finish(result.as_ref().map_or_else(|e| e.code.as_str(), |_| "ok"))
        .await;
    match result {
        Ok(out) => Json(json!({
            "request_id": ctx.id,
            "columns": out.columns,
            "rows": out.rows,
            "truncated": out.truncated,
        }))
        .into_response(),
        Err(e) => e.into_response(),
    }
}

pub(crate) async fn run_sql(
    state: &State,
    ctx: &RequestCtx,
    admitted: &requests::Admitted,
    operation: &str,
    params: &Map<String, Value>,
) -> ApiResult<sql::Output> {
    let sql_trace = ctx.trace.child();
    let start_ns = crate::telemetry::Telemetry::now_unix_nano();
    let s = &admitted.snapshot;
    let res = async {
        let ResourceConfig::Sql(cfg) = &admitted.config else {
            return Err(ApiError::new(Code::UnsupportedCapability));
        };
        let op = cfg
            .operations
            .iter()
            .find(|o| o.name == operation)
            .ok_or_else(|| ApiError::new(Code::NotFound))?;
        let limits = sql::Limits::of(&state.kernel, cfg, op);
        let Client::Sql(pool) = state
            .client(&s.resource_id, s.resource_revision, &admitted.config)
            .await?
        else {
            return Err(ApiError::internal("sql resource built a non-sql client"));
        };
        sql::run(&pool, &cfg.schema, op, params, limits).await
    }
    .await;
    let (rows, trunc, err) = match &res {
        Ok(o) => (Some(o.rows.len()), o.truncated, None),
        Err(e) => (None, false, Some(e.code.as_str())),
    };
    state.telemetry.record_sql(
        SpanScope {
            trace: &sql_trace,
            app_id: &s.app_id,
            resource_id: &s.resource_id,
            request_id: ctx.id,
            start_unix_nano: start_ns,
        },
        operation,
        rows,
        trunc,
        err,
    );
    res
}

/// The caller's own request on this app. Another principal's id is `not_found`.
#[utoipa::path(get, path = "/_mw/api/v1/requests/{id}", tag = "requests", params(("id" = String, Path)), responses((status = 200, description = "The caller's own request status", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn request_status(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(id): PathArgs<Uuid>,
) -> ApiResult<Json<Value>> {
    let mut conn = state.kernel.db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, app.session.principal.id, &app.app_id).await? {
        return Err(ctx.err(Code::Forbidden));
    }
    drop(conn);
    let row = request_row(
        &state.kernel.db,
        id,
        Some((&app.app_id, app.session.principal.id)),
    )
    .await?;
    row.map(Json).ok_or_else(|| ctx.err(Code::NotFound))
}

pub async fn request_row(db: &PgPool, id: Uuid, scope: Option<(&str, Uuid)>) -> ApiResult<Option<Value>> {
    let row: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                  'id', q.id, 'app_id', q.app_id, 'release', q.release, 'principal_id', q.principal_id,
                  'resource_id', q.resource_id, 'resource_revision', q.resource_revision,
                  'operation', q.operation, 'outcome', q.outcome, 'started_at', q.started_at,
                  'finished_at', q.finished_at, 'duration_ms', q.duration_ms,
                  'billing', CASE WHEN p.request_id IS NULL THEN NULL ELSE jsonb_build_object(
                      'state', p.state, 'operation', p.operation, 'resource_id', p.resource_id,
                      'est_tokens', p.est_tokens, 'input_tokens', p.input_tokens,
                      'output_tokens', p.output_tokens, 'cost_micros', p.cost_micros,
                      'unresolved_reason', p.unresolved_reason) END)
           FROM resource_requests q LEFT JOIN paid_operations p ON p.request_id = q.id
          WHERE q.id = $1 AND ($2::text IS NULL OR (q.app_id = $2 AND q.principal_id = $3))",
    )
    .bind(id)
    .bind(scope.map(|s| s.0))
    .bind(scope.map(|s| s.1))
    .fetch_optional(db)
    .await?;
    Ok(row)
}

#[utoipa::path(get, path = "/_mw/api/v1/usage", tag = "requests", responses((status = 200, description = "The app's period usage", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn usage(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
) -> ApiResult<Json<Value>> {
    let mut conn = state.kernel.db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, app.session.principal.id, &app.app_id).await? {
        return Err(ctx.err(Code::Forbidden));
    }
    drop(conn);
    let summary = ledger::usage_summaries(&state.kernel.db, &[app.app_id])
        .await?
        .pop()
        .ok_or_else(|| ApiError::internal("usage summary returned no row"))?;
    Ok(Json(summary))
}
