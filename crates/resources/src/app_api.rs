//! App-origin routes under `/_mw/api/v1`: discovery, named SQL reads, the caller's own
//! request status and the app's period usage. Model and vector routes live in their modules.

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
    accounting::period_of,
    config::{ResourceConfig, try_load_revision},
    requests::{self, Ask},
    sql,
    state::{Client, State},
};

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct SqlBody {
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
    let ask = Ask {
        ctx: &ctx,
        app: &app.app_id,
        principal: app.session.principal.id,
        resource: &resource,
        op: Operation::SqlQuery,
    };
    let parsed: SqlBody = match crate::body::parse(&body, &crate::body::Keys::Any, "sql") {
        Ok(b) => b,
        Err(e) => return requests::refused(&state.kernel.db, &ask, e).await.into_response(),
    };
    let admitted = match requests::admit(&state.kernel.db, &ask).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let result = run_sql(&state, &admitted, &operation, &parsed.params).await;
    let outcome = result.as_ref().map_or_else(|e| e.code.as_str(), |_| "ok");
    requests::finish(&state.kernel.db, ctx.id, outcome).await;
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

async fn run_sql(
    state: &State,
    admitted: &requests::Admitted,
    operation: &str,
    params: &Map<String, Value>,
) -> ApiResult<sql::Output> {
    let ResourceConfig::Sql(cfg) = &admitted.config else {
        return Err(ApiError::new(Code::UnsupportedCapability));
    };
    let op = cfg
        .operations
        .iter()
        .find(|o| o.name == operation)
        .ok_or_else(|| ApiError::new(Code::NotFound))?;
    let limits = sql::Limits::of(&state.kernel, cfg, op);
    let s = &admitted.snapshot;
    let Client::Sql(pool) = state
        .client(&s.resource_id, s.resource_revision, &admitted.config)
        .await?
    else {
        return Err(ApiError::internal("sql resource built a non-sql client"));
    };
    sql::run(&pool, &cfg.schema, op, params, limits).await
}

/// Sanitized app view: active release, the session's CSRF token, and the operations this user
/// may call through this app (all three grants, resource enabled). SQL resources list their
/// named operations and typed parameters, never the statement or the credential; vector
/// resources list only the corpora granted to both the app and the user.
#[utoipa::path(get, path = "/_mw/api/v1/app", tag = "app", responses((status = 200, description = "The app, release, principal, CSRF token and granted resources with their capabilities", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn app_info(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
) -> ApiResult<([(axum::http::HeaderName, &'static str); 1], Json<Value>)> {
    let db = &state.kernel.db;
    let principal = &app.session.principal;
    let mut conn = db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, principal.id, &app.app_id).await? {
        return Err(ctx.err(Code::Forbidden));
    }
    let (name, release): (String, Option<String>) =
        sqlx::query_as("SELECT display_name, active_release FROM apps WHERE id = $1")
            .bind(&app.app_id)
            .fetch_one(&mut *conn)
            .await?;
    let rows: Vec<(String, String, String, i32, Vec<String>)> = sqlx::query_as(
        "SELECT r.id, r.kind, r.display_name, r.current_revision, array_agg(ag.operation ORDER BY ag.operation)
           FROM resources r
           JOIN app_resource_grants ag ON ag.resource_id = r.id AND ag.app_id = $1
           JOIN user_resource_grants ug ON ug.resource_id = r.id AND ug.principal_id = $2 AND ug.operation = ag.operation
          WHERE r.enabled
          GROUP BY r.id, r.kind, r.display_name, r.current_revision ORDER BY r.id",
    )
    .bind(&app.app_id)
    .bind(principal.id)
    .fetch_all(&mut *conn)
    .await?;
    let mut resources = Vec::with_capacity(rows.len());
    for (id, kind, display_name, revision, operations) in rows {
        let mut entry =
            json!({ "id": id, "kind": kind, "display_name": display_name, "operations": operations });
        let granted = |op: Operation| operations.iter().any(|o| o == op.as_str());
        let model_ops: Vec<Operation> = [
            Operation::ModelGenerate,
            Operation::ModelEmbed,
            Operation::ModelDecide,
        ]
        .into_iter()
        .filter(|op| granted(*op))
        .collect();
        if granted(Operation::SqlQuery) || !model_ops.is_empty() {
            // A stored revision that fails a save rule (logged by `try_load_revision`) leaves this
            // resource out of the listing; calls to it still fail closed. Database errors answer.
            let Some((_, config, _)) = try_load_revision(&mut conn, &id, revision).await? else {
                tracing::warn!(resource = %id, revision, "resource left out of the app listing");
                continue;
            };
            match config {
                ResourceConfig::Sql(cfg) if granted(Operation::SqlQuery) => {
                    entry["sql_operations"] = cfg.operations.iter().map(sql_operation_view).collect();
                }
                // The output kind (and labels), so a client can render the result by kind.
                // The capability matrix of the granted operations, and a decision's output kind
                // (and labels), so a client can build requests and render results by kind.
                ResourceConfig::Model(m) => {
                    // A missing connection row leaves this resource out, like a bad revision;
                    // database errors answer.
                    let row = match &m.connection {
                        Some(c) => match crate::connection::load(&mut conn, c).await? {
                            Some(row) => Some(row),
                            None => {
                                tracing::warn!(resource = %id, revision, "resource left out of the app listing");
                                continue;
                            }
                        },
                        None => None,
                    };
                    let shape = crate::capabilities::Shape::of(&m, row.as_ref());
                    let limits = &state.kernel.config.limits;
                    entry["capabilities"] = crate::capabilities::matrix(&m, shape, limits, &model_ops);
                    if let Some(d) = m.decide.filter(|_| granted(Operation::ModelDecide)) {
                        entry["decide_output"] = d.app_view();
                    }
                }
                _ => {}
            }
        }
        if granted(Operation::VectorSearch) || granted(Operation::SearchQuery) {
            let corpora: Vec<String> = sqlx::query_scalar(
                "SELECT ac.corpus FROM app_corpus_grants ac
                   JOIN user_corpus_grants uc
                     ON uc.resource_id = ac.resource_id AND uc.corpus = ac.corpus AND uc.principal_id = $3
                  WHERE ac.app_id = $1 AND ac.resource_id = $2 ORDER BY ac.corpus",
            )
            .bind(&app.app_id)
            .bind(&id)
            .bind(principal.id)
            .fetch_all(&mut *conn)
            .await?;
            let Some((_, config, _)) = try_load_revision(&mut conn, &id, revision).await? else {
                tracing::warn!(resource = %id, revision, "resource left out of the app listing");
                continue;
            };
            if let ResourceConfig::Vector(v) = &config
                && granted(Operation::SearchQuery)
            {
                // The adapter is the connection's protocol; a missing row leaves the resource out.
                let adapter = match &v.connection {
                    Some(c) => match crate::connection::load(&mut conn, c).await? {
                        Some(row) => crate::search::view::adapter(row.protocol),
                        None => {
                            tracing::warn!(resource = %id, revision, "resource left out of the app listing");
                            continue;
                        }
                    },
                    None => "pgvector",
                };
                entry["capabilities"] = crate::search::view::matrix(v, adapter, &state.kernel.config.limits);
            }
            entry["corpora"] = crate::search::view::corpora(&state, &id, revision, &config, &corpora)
                .await
                .into();
        }
        resources.push(entry);
    }
    // Carries the session's CSRF token, so no cache may keep it.
    let no_store = [(axum::http::header::CACHE_CONTROL, "no-store")];
    Ok((
        no_store,
        Json(json!({
            "app": { "id": app.app_id, "display_name": name, "active_release": release },
            "release": release,
            "principal": { "id": principal.id, "display_name": principal.display_name },
            "csrf_token": app.session.csrf_token,
            "resources": resources,
        })),
    ))
}

fn sql_operation_view(op: &crate::config::SqlOperation) -> Value {
    let params: Vec<Value> = op
        .params
        .iter()
        .map(|p| json!({ "name": p.name, "type": p.ty, "required": p.required, "max_len": p.max_len, "min": p.min, "max": p.max }))
        .collect();
    json!({ "name": op.name, "description": op.description, "params": params })
}

/// The caller's own request on this app. Another principal's id is `not_found`.
#[utoipa::path(get, path = "/_mw/api/v1/requests/{id}", tag = "requests", params(("id" = String, Path)), responses((status = 200, description = "The caller's own request status", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn request_status(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(id): PathArgs<Uuid>,
) -> ApiResult<Json<Value>> {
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
    Ok(Json(usage_summary(&state.kernel.db, &app.app_id).await?))
}

/// Period usage for one app: limits, settled usage and open or unresolved holds.
pub async fn usage_summary(db: &PgPool, app: &str) -> ApiResult<Value> {
    let period = period_of(time::OffsetDateTime::now_utc());
    let v: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                  'app_id', $1::text, 'period', $2::date,
                  'token_limit', b.token_limit, 'cost_limit_micros', b.cost_limit_micros,
                  'max_concurrent', b.max_concurrent,
                  'settled_tokens', COALESCE(SUM(COALESCE(p.input_tokens, 0) + COALESCE(p.output_tokens, 0))
                                       FILTER (WHERE p.state = 'settled' AND p.period = $2), 0),
                  'settled_cost_micros', COALESCE(SUM(p.cost_micros) FILTER (WHERE p.state = 'settled' AND p.period = $2), 0),
                  'open_tokens', COALESCE(SUM(p.est_tokens) FILTER (WHERE p.state IN ('reserved', 'dispatched')), 0),
                  'unresolved_tokens', COALESCE(SUM(p.est_tokens) FILTER (WHERE p.state = 'unresolved'), 0),
                  'unresolved_count', COUNT(p.request_id) FILTER (WHERE p.state = 'unresolved'))
           FROM (SELECT $1::text AS app_id) a
           LEFT JOIN app_budgets b ON b.app_id = a.app_id
           LEFT JOIN paid_operations p ON p.app_id = a.app_id
          GROUP BY b.token_limit, b.cost_limit_micros, b.max_concurrent",
    )
    .bind(app)
    .bind(period)
    .fetch_one(db)
    .await?;
    Ok(v)
}
