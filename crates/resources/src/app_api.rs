//! App-origin routes under `/_mw/api/v1`: discovery, named SQL reads, the caller's own
//! request status and the app's period usage. Model and vector routes live in their modules.

use std::collections::HashMap;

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
    config::{ResourceConfig, try_load_revision},
    ledger,
    requests::{self, Ask},
    sql,
    state::{Client, State},
};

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
    let ask = Ask {
        ctx: &ctx,
        app: &app.app_id,
        principal: app.session.principal.id,
        resource: &resource,
        op: Operation::SqlQuery,
        api_key_id: None,
        key_monthly_budget_micros: None,
        key_tpm_limit: None,
    };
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
        &sql_trace,
        &s.app_id,
        &s.resource_id,
        operation,
        ctx.id,
        start_ns,
        rows,
        trunc,
        err,
    );
    res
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
    let (name, release, store_threads): (String, Option<String>, bool) =
        sqlx::query_as("SELECT display_name, active_release, store_threads FROM apps WHERE id = $1")
            .bind(&app.app_id)
            .fetch_one(&mut *conn)
            .await?;
    let stored_thread_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM threads WHERE app_id = $1 AND principal_id = $2")
            .bind(&app.app_id)
            .bind(principal.id)
            .fetch_one(&mut *conn)
            .await?;
    // Every granted resource with its stored revision and corpora, decoded once each; then every
    // connection those revisions name, in one read.
    let mut listed = Vec::new();
    for mut row in granted_resources(&mut conn, &app.app_id, principal.id).await? {
        // A stored revision that fails a save rule (logged) leaves this resource out of the
        // listing; calls to it still fail closed. Database errors answer.
        let Some(config) = decode_revision(&mut conn, &mut row).await? else {
            tracing::warn!(resource = %row.id, revision = row.revision, "resource left out of the app listing");
            continue;
        };
        listed.push((row, config));
    }
    let connections = load_connections(&mut conn, &listed).await?;
    let mut resources = Vec::with_capacity(listed.len());
    for (row, config) in listed {
        let GrantedResource {
            id,
            kind,
            display_name,
            revision,
            operations,
            corpora,
            ..
        } = row;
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
            match &config {
                ResourceConfig::Sql(cfg) if granted(Operation::SqlQuery) => {
                    entry["sql_operations"] = cfg.operations.iter().map(sql_operation_view).collect();
                }
                // The output kind (and labels), so a client can render the result by kind.
                // The capability matrix of the granted operations, and a decision's output kind
                // (and labels), so a client can build requests and render results by kind.
                ResourceConfig::Model(m) => {
                    // A missing connection row leaves this resource out, like a bad revision.
                    let row = match &m.connection {
                        Some(c) => match connections.get(c) {
                            Some(row) => Some(row),
                            None => {
                                tracing::warn!(resource = %id, revision, "resource left out of the app listing");
                                continue;
                            }
                        },
                        None => None,
                    };
                    let shape = crate::capabilities::Shape::of(m, row);
                    let limits = &state.kernel.config.limits;
                    entry["capabilities"] = crate::capabilities::matrix(m, shape, limits, &model_ops);
                    if let Some(d) = m.decide.as_ref().filter(|_| granted(Operation::ModelDecide)) {
                        entry["decide_output"] = d.app_view();
                    }
                }
                _ => {}
            }
        }
        if granted(Operation::VectorSearch) || granted(Operation::SearchQuery) {
            if let ResourceConfig::Vector(v) = &config
                && granted(Operation::SearchQuery)
            {
                // The adapter is the connection's protocol; a missing row leaves the resource out.
                let protocol = match &v.connection {
                    Some(c) => match connections.get(c) {
                        Some(row) => Some(row.protocol),
                        None => {
                            tracing::warn!(resource = %id, revision, "resource left out of the app listing");
                            continue;
                        }
                    },
                    None => None,
                };
                entry["capabilities"] = crate::search::view::matrix(v, protocol, &state.kernel.config.limits);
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
            "app": {
                "id": app.app_id,
                "display_name": name,
                "active_release": release,
                "store_threads": store_threads,
            },
            "release": release,
            "principal": { "id": principal.id, "display_name": principal.display_name },
            "csrf_token": app.session.csrf_token,
            "stored_thread_count": stored_thread_count,
            "resources": resources,
        })),
    ))
}

/// A resource this user may call through this app: its granted operations (never empty: the
/// grants are inner-joined), the stored config of
/// its current revision (`None` when that row is missing), and the corpora granted to both.
#[derive(sqlx::FromRow)]
pub(crate) struct GrantedResource {
    pub id: String,
    pub kind: String,
    pub display_name: String,
    pub created: i64,
    pub revision: i32,
    pub operations: Vec<String>,
    pub capabilities: Vec<String>,
    config: Option<Value>,
    pub corpora: Vec<String>,
}

pub(crate) async fn granted_resources(
    conn: &mut sqlx::PgConnection,
    app: &str,
    principal: Uuid,
) -> ApiResult<Vec<GrantedResource>> {
    Ok(sqlx::query_as(
        "SELECT g.id, g.kind, g.display_name, g.created, g.revision, g.operations,
                COALESCE(v.capabilities, ARRAY[]::text[]) AS capabilities, v.config,
                ARRAY(SELECT ac.corpus FROM app_corpus_grants ac
                       WHERE ac.app_id = $1 AND ac.resource_id = g.id
                         AND (EXISTS (SELECT 1 FROM user_corpus_grants uc
                                       WHERE uc.resource_id = ac.resource_id
                                         AND uc.corpus = ac.corpus
                                         AND uc.principal_id = $2)
                              OR EXISTS (SELECT 1 FROM group_members gm
                                           JOIN group_corpus_grants gc ON gc.group_id = gm.group_id
                                          WHERE gm.principal_id = $2
                                            AND gc.resource_id = ac.resource_id
                                            AND gc.corpus = ac.corpus))
                       ORDER BY ac.corpus) AS corpora
           FROM (SELECT r.id, r.kind, r.display_name,
                        extract(epoch FROM r.created_at)::bigint AS created,
                        r.current_revision AS revision,
                        array_agg(ag.operation ORDER BY ag.operation) AS operations
                   FROM resources r
                   JOIN apps a ON a.id = $1 AND a.enabled
                   JOIN app_resource_grants ag ON ag.resource_id = r.id AND ag.app_id = a.id
                  WHERE r.enabled
                    AND (EXISTS (SELECT 1 FROM user_app_access ua
                                  WHERE ua.app_id = a.id AND ua.principal_id = $2)
                         OR EXISTS (SELECT 1 FROM group_members gm
                                      JOIN group_app_access ga ON ga.group_id = gm.group_id
                                     WHERE gm.principal_id = $2 AND ga.app_id = a.id))
                    AND (EXISTS (SELECT 1 FROM user_resource_grants ug
                                  WHERE ug.resource_id = r.id
                                    AND ug.principal_id = $2
                                    AND ug.operation = ag.operation)
                         OR EXISTS (SELECT 1 FROM group_members gm
                                      JOIN group_resource_grants gg ON gg.group_id = gm.group_id
                                     WHERE gm.principal_id = $2
                                       AND gg.resource_id = r.id
                                       AND gg.operation = ag.operation))
                  GROUP BY r.id, r.kind, r.display_name, r.created_at, r.current_revision) g
           LEFT JOIN resource_revisions v ON v.resource_id = g.id AND v.revision = g.revision
          ORDER BY g.id",
    )
    .bind(app)
    .bind(principal)
    .fetch_all(conn)
    .await?)
}

/// The row's stored config, decoded and checked once. A missing revision row is a database
/// error, as in `try_load_revision`. A config that fails is read again through
/// `try_load_revision`, which logs the failed rule without the value and answers `None`.
pub(crate) async fn decode_revision(
    conn: &mut sqlx::PgConnection,
    row: &mut GrantedResource,
) -> ApiResult<Option<ResourceConfig>> {
    let raw = row.config.take().ok_or(sqlx::Error::RowNotFound)?;
    match ResourceConfig::parse(&row.kind, raw) {
        Ok(config) => Ok(Some(config)),
        Err(_) => Ok(try_load_revision(conn, &row.id, row.revision)
            .await?
            .map(|(_, config, _)| config)),
    }
}

/// Every connection the listed model and vector configs name, by id, in one read.
async fn load_connections(
    conn: &mut sqlx::PgConnection,
    listed: &[(GrantedResource, ResourceConfig)],
) -> ApiResult<HashMap<String, crate::connection::Row>> {
    let ids: Vec<&str> = listed
        .iter()
        .filter_map(|(_, config)| match config {
            ResourceConfig::Model(m) => m.connection.as_deref(),
            ResourceConfig::Vector(v) => v.connection.as_deref(),
            _ => None,
        })
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = format!(
        "SELECT {} FROM connections WHERE id = ANY($1)",
        crate::connection::COLUMNS
    );
    let rows: Vec<crate::connection::Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(conn)
        .await?;
    Ok(rows.into_iter().map(|r| (r.id.clone(), r)).collect())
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
    let summary = ledger::usage_summaries(&state.kernel.db, &[app.app_id])
        .await?
        .pop()
        .ok_or_else(|| ApiError::internal("usage summary returned no row"))?;
    Ok(Json(summary))
}
