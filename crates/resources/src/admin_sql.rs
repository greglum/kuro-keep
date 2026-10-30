//! Operator SQL tools: schema browsing and the dry run (docs/SQL.md). Both run through the same
//! guarded execution as app calls. A dry run of a proposed config uses its own short-lived pool,
//! never the cached one, and is audited by operation and parameter names, never values (a
//! proposed config also records what it tried: engine, schema, `database_url` reference and
//! statement, read before the config is validated so a refused one is recorded too).

use std::time::Instant;

use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Body, Code, Kernel, PathArgs,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    secret::SecretRef,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    config::{ResourceConfig, SqlConfig, is_ident, load_revision},
    sql::{self, Limits, Pool, schema},
    state::{Client, State},
};

/// Rows a dry run shows at most.
pub const DRY_RUN_ROWS: usize = 20;

/// The current revision of a SQL resource and its cached pool.
async fn current(state: &State, id: &str) -> ApiResult<(i32, SqlConfig, Pool)> {
    let mut conn = state.kernel.db.acquire().await?;
    let rev: i32 = sqlx::query_scalar("SELECT current_revision FROM resources WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| ApiError::new(Code::NotFound))?;
    let (_, cfg, _) = load_revision(&mut conn, id, rev).await?;
    drop(conn);
    let ResourceConfig::Sql(sql_cfg) = &cfg else {
        return Err(ApiError::new(Code::UnsupportedCapability));
    };
    let Client::Sql(pool) = state.client(id, rev, &cfg).await? else {
        return Err(ApiError::internal("sql resource built a non-sql client"));
    };
    Ok((rev, sql_cfg.clone(), pool))
}

fn browse_limits(kernel: &Kernel) -> Limits {
    let l = &kernel.config.limits;
    Limits {
        max_rows: schema::MAX_ROWS,
        max_bytes: 1 << 20,
        timeout_ms: l.sql_timeout_ms,
    }
}

/// `GET /admin/resources/{id}/schema`.
#[utoipa::path(get, path = "/api/v1/admin/resources/{id}/schema", tag = "resources", params(("id" = String, Path)), responses((status = 200, description = "Tables and columns through the resource login", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn browse(
    AxState(state): AxState<State>,
    _op: Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    let (_, cfg, pool) = current(&state, &id).await?;
    let v = schema::browse(&pool, cfg.engine, &cfg.schema, browse_limits(&state.kernel)).await?;
    Ok(Json(v))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DryRunBody {
    operation: String,
    #[serde(default)]
    params: Map<String, Value>,
    /// A proposed SQL config, validated as a revision would be. Absent: the current revision.
    #[serde(default)]
    config: Option<Value>,
}

/// `POST /admin/resources/{id}/dry-run`.
#[utoipa::path(post, path = "/api/v1/admin/resources/{id}/dry-run", tag = "resources", params(("id" = String, Path)), request_body = serde_json::Value, responses((status = 200, description = "At most 20 rows of one named operation", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn dry_run(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
    Body(b): Body<DryRunBody>,
) -> ApiResult<Json<Value>> {
    let actor = op.principal.id;
    let db = &state.kernel.db;
    let mut detail = json!({
        "operation": b.operation,
        "params": b.params.keys().collect::<Vec<_>>(),
        "proposed": b.config.is_some(),
    });
    let result = run(&state, &id, &b, &mut detail).await;
    match result {
        Ok(v) => {
            let ev = Event::success(actor, ctx.id, "resource.dry_run", ("resource", &id), detail);
            audit::record(db, ev).await?;
            Ok(Json(v))
        }
        Err(e) => {
            detail["code"] = json!(e.code.as_str());
            audit::refused(db, actor, ctx.id, "resource.dry_run", ("resource", &id), detail).await;
            Err(e)
        }
    }
}

async fn run(state: &State, id: &str, b: &DryRunBody, detail: &mut Value) -> ApiResult<Value> {
    let (revision, cfg, pool, owned) = match &b.config {
        None => {
            let (rev, cfg, pool) = current(state, id).await?;
            (Some(rev), cfg, pool, false)
        }
        Some(raw) => {
            let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM resources WHERE id = $1")
                .bind(id)
                .fetch_optional(&state.kernel.db)
                .await?;
            match kind.as_deref() {
                None => return Err(ApiError::new(Code::NotFound)),
                Some("sql") => {}
                Some(_) => return Err(ApiError::new(Code::UnsupportedCapability)),
            }
            record_proposed(detail, raw, &b.operation);
            let parsed = ResourceConfig::parse("sql", raw.clone())?;
            let ResourceConfig::Sql(cfg) = &parsed else {
                return Err(ApiError::internal("sql config parsed as another kind"));
            };
            sql::engine_allowed(&state.kernel, cfg.engine).map_err(ApiError::validation)?;
            parsed.check_database_ref(&state.kernel).await?;
            let cfg = cfg.clone();
            // One connection, closed after the run: a proposed config never enters the cache.
            let pool = sql::connect(&state.kernel, &cfg, 1).await?;
            (None, cfg, pool, true)
        }
    };
    detail["revision"] = json!(revision);
    let result = async {
        let op = cfg
            .operations
            .iter()
            .find(|o| o.name == b.operation)
            .ok_or_else(|| ApiError::validation(format!("unknown operation {}", b.operation)))?;
        let mut limits = Limits::of(&state.kernel, &cfg, op);
        limits.max_rows = limits.max_rows.min(DRY_RUN_ROWS);
        let started = Instant::now();
        let out = sql::run(&pool, &cfg.schema, op, &b.params, limits).await?;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        detail["rows"] = json!(out.rows.len());
        detail["truncated"] = json!(out.truncated);
        detail["elapsed_ms"] = json!(elapsed_ms);
        Ok(json!({
            "operation": op.name,
            "engine": cfg.engine.as_str(),
            "revision": revision,
            "columns": out.columns,
            "rows": out.rows,
            "truncated": out.truncated,
            "elapsed_ms": elapsed_ms,
        }))
    }
    .await;
    if owned {
        pool.close().await;
    }
    result
}

/// What a proposed config tried, read from its raw JSON before validation so a config the save
/// rules refuse is audited too. A proposed config is not stored anywhere else. Each field is
/// recorded only in its valid form: the engine name, a lowercase schema, and the `database_url`
/// reference only when it is one (`env:` or `file:`), since a pasted URL could hold a password;
/// otherwise `"invalid"`. Then the requested operation's statement, never parameter values.
fn record_proposed(detail: &mut Value, raw: &Value, operation: &str) {
    let field = |k: &str| raw.get(k).and_then(Value::as_str);
    let engine = match raw.get("engine") {
        None => Some("postgres"),
        Some(_) => field("engine").filter(|e| matches!(*e, "postgres" | "mysql" | "sqlserver")),
    };
    detail["engine"] = json!(engine.unwrap_or("invalid"));
    detail["schema"] = json!(field("schema").filter(|s| is_ident(s)).unwrap_or("invalid"));
    let reference = field("database_url").filter(|r| SecretRef::try_from(r.to_string()).is_ok());
    detail["database_url"] = json!(reference.unwrap_or("invalid"));
    let sql = raw
        .get("operations")
        .and_then(Value::as_array)
        .and_then(|ops| {
            ops.iter()
                .find(|o| o.get("name").and_then(Value::as_str) == Some(operation))
        })
        .and_then(|o| o.get("sql"))
        .and_then(Value::as_str);
    if let Some(sql) = sql {
        detail["sql"] = json!(sql.chars().take(10_000).collect::<String>());
    }
}
