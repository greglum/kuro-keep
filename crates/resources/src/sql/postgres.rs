//! PostgreSQL: typed bound parameters, a `READ ONLY` transaction with a local
//! `statement_timeout` and search path, rows streamed and capped by count and bytes. After the
//! rollback the session's advisory locks and settings are reset before the connection returns
//! to the pool.
//!
//! Cancellation: if the handler is dropped (client gone), hits its deadline or truncates, the
//! connection is closed instead of returned to the pool and `pg_cancel_backend` is sent for its
//! backend pid over its own short-lived connection (not the pool, which may be full), so the
//! server-side statement stops. The cancel, connect included, gets `CANCEL_TIMEOUT`, so an
//! unreachable server cannot pile up cancel tasks. `statement_timeout` is the backstop if the
//! cancel cannot be delivered.

use futures::StreamExt;
use kernel::{ApiError, ApiResult, Code};
use serde_json::{Map, Value};
use sqlx::{Column, PgPool, Postgres, Row, TypeInfo, pool::PoolConnection, postgres::PgRow};
use time::format_description::well_known::Rfc3339;
use tokio::time::{Duration, Instant, timeout_at};

use super::{Bound, Limits, Output, bind_params, timed_out};
use crate::config::SqlOperation;

/// Longest a cancel may take, connect included, before it is abandoned.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// Closes the connection and cancels its backend unless the statement finished cleanly.
struct Guard {
    pool: PgPool,
    pid: i32,
    conn: Option<PoolConnection<Postgres>>,
    clean: bool,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.clean {
            return;
        }
        if let Some(conn) = self.conn.as_mut() {
            conn.close_on_drop();
        }
        if self.pid == 0 {
            return;
        }
        let (opts, pid) = (self.pool.connect_options(), self.pid);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(tokio::time::timeout(CANCEL_TIMEOUT, async move {
                if let Ok(mut c) = <sqlx::PgConnection as sqlx::Connection>::connect_with(&opts).await {
                    let _ = sqlx::query("SELECT pg_cancel_backend($1)")
                        .bind(pid)
                        .execute(&mut c)
                        .await;
                    let _ = sqlx::Connection::close(c).await;
                }
            }));
        }
    }
}

fn db_error(e: sqlx::Error) -> ApiError {
    if let sqlx::Error::Database(d) = &e {
        let code = d.code().map(|c| c.into_owned()).unwrap_or_default();
        tracing::warn!(sqlstate = %code, "sql resource statement failed");
        if code == "57014" {
            return timed_out();
        }
        return ApiError::new(Code::UpstreamFailed);
    }
    ApiError::from(e)
}

pub async fn run(
    pool: &PgPool,
    schema: &str,
    op: &SqlOperation,
    params: &Map<String, Value>,
    l: Limits,
) -> ApiResult<Output> {
    let bound = bind_params(op, params)?;
    // The pool's own acquire timeout (5 s) bounds waiting for a connection; a timeout there
    // is `overloaded`. The statement deadline starts once a connection is held.
    let conn = pool.acquire().await.map_err(|e| match e {
        sqlx::Error::PoolTimedOut => ApiError::new(Code::Overloaded),
        other => db_error(other),
    })?;
    let deadline = Instant::now() + Duration::from_millis(l.timeout_ms + 250);
    let mut g = Guard {
        pool: pool.clone(),
        pid: 0,
        conn: Some(conn),
        clean: false,
    };
    let c = g
        .conn
        .as_mut()
        .ok_or_else(|| ApiError::internal("connection missing"))?;
    let ident = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()").fetch_one(&mut **c);
    g.pid = timeout_at(deadline, ident)
        .await
        .map_err(|_| timed_out())?
        .map_err(db_error)?;
    // Both values are validated (integer, lowercase identifier), so formatting is safe here.
    // `standard_conforming_strings` is pinned to the quoting the statement lexer assumes: a
    // backslash escapes only inside `E'...'`.
    let setup = format!(
        "SET LOCAL statement_timeout = {}; SET LOCAL search_path = {}; SET LOCAL standard_conforming_strings = on",
        l.timeout_ms, schema
    );
    let setup_run = async {
        sqlx::raw_sql("BEGIN READ ONLY").execute(&mut **c).await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(setup)).execute(&mut **c).await
    };
    timeout_at(deadline, setup_run)
        .await
        .map_err(|_| timed_out())?
        .map_err(db_error)?;

    let mut q = sqlx::query(sqlx::AssertSqlSafe(op.sql.clone()));
    for b in bound {
        q = match b {
            Bound::Text(v) => q.bind(v),
            Bound::Int(v) => q.bind(v),
            Bound::Bool(v) => q.bind(v),
            Bound::Date(v) => q.bind(v),
        };
    }
    let mut out = Output::default();
    let mut bytes = 0usize;
    {
        let mut stream = q.fetch(&mut **c);
        loop {
            let next = timeout_at(deadline, stream.next())
                .await
                .map_err(|_| timed_out())?;
            let Some(row) = next else { break };
            let row = row.map_err(db_error)?;
            if out.columns.is_empty() {
                out.columns = row.columns().iter().map(|c| c.name().to_owned()).collect();
            }
            if !out.push(cells(&row)?, &mut bytes, &l) {
                break;
            }
        }
    }
    if !out.truncated {
        timeout_at(deadline, sqlx::raw_sql("ROLLBACK").execute(&mut **c))
            .await
            .map_err(|_| timed_out())?
            .map_err(db_error)?;
        // A query can take a session advisory lock through a function that runs SQL text
        // (`query_to_xml('select pg_advisory_lock(1)', ...)`, `ts_stat`), and the lock outlives
        // the rollback. Release it, and any session setting, before the connection goes back
        // to the pool. `RESET ALL` keeps the connect-time parameters and sqlx's prepared
        // statements (`DISCARD ALL` would drop them). If either fails, the connection is closed.
        // Schema-qualified, so a function the login's search path finds first cannot stand in.
        let reset = sqlx::raw_sql("SELECT pg_catalog.pg_advisory_unlock_all(); RESET ALL").execute(&mut **c);
        if let Err(e) = timeout_at(deadline, reset).await.map_err(|_| timed_out())? {
            tracing::warn!(kind = %crate::state::db_kind(&e), "sql resource session reset failed; closing the connection");
            c.close_on_drop();
        }
        g.clean = true;
    }
    Ok(out)
}

fn cells(row: &PgRow) -> ApiResult<Vec<Value>> {
    (0..row.len()).map(|i| cell(row, i)).collect()
}

fn cell(row: &PgRow, i: usize) -> ApiResult<Value> {
    let ty = row.column(i).type_info().name().to_owned();
    let bad = |e: sqlx::Error| {
        ApiError::internal(format!(
            "cannot decode {ty} column: {}",
            crate::state::db_kind(&e)
        ))
    };
    let v = match ty.as_str() {
        "BOOL" => row.try_get::<Option<bool>, _>(i).map(|v| v.map(Value::from)),
        "INT2" => row.try_get::<Option<i16>, _>(i).map(|v| v.map(Value::from)),
        "INT4" => row.try_get::<Option<i32>, _>(i).map(|v| v.map(Value::from)),
        "INT8" => row.try_get::<Option<i64>, _>(i).map(|v| v.map(Value::from)),
        "FLOAT4" => row.try_get::<Option<f32>, _>(i).map(|v| v.map(Value::from)),
        "FLOAT8" => row.try_get::<Option<f64>, _>(i).map(|v| v.map(Value::from)),
        "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" => {
            row.try_get::<Option<String>, _>(i).map(|v| v.map(Value::from))
        }
        "UUID" => row
            .try_get::<Option<uuid::Uuid>, _>(i)
            .map(|v| v.map(|u| Value::from(u.to_string()))),
        "JSON" | "JSONB" => row.try_get::<Option<Value>, _>(i),
        "DATE" => row
            .try_get::<Option<time::Date>, _>(i)
            .map(|v| v.map(|d| Value::from(d.to_string()))),
        "TIMESTAMPTZ" => row
            .try_get::<Option<time::OffsetDateTime>, _>(i)
            .map(|v| v.and_then(|t| t.format(&Rfc3339).ok()).map(Value::from)),
        "TIMESTAMP" => row
            .try_get::<Option<time::PrimitiveDateTime>, _>(i)
            .map(|v| v.map(|t| Value::from(t.to_string()))),
        // Cast other types (numeric, arrays) to text or float8 in the approved view.
        _ => return Err(ApiError::internal(format!("unsupported column type {ty}"))),
    };
    Ok(v.map_err(bad)?.unwrap_or(Value::Null))
}
