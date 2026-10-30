//! Named SQL execution: typed bound parameters, a `READ ONLY` transaction with a local
//! `statement_timeout` and search path, rows streamed and capped by count and bytes.
//!
//! Cancellation: if the handler is dropped (client gone), hits its deadline or truncates, the
//! connection is closed instead of returned to the pool and `pg_cancel_backend` is sent for its
//! backend pid over its own short-lived connection (not the pool, which may be full), so the
//! server-side statement stops. `statement_timeout` is the backstop if the cancel cannot be
//! delivered.

use futures::StreamExt;
use kernel::{ApiError, ApiResult, Code};
use serde_json::{Map, Value};
use sqlx::{Column, PgPool, Postgres, Row, TypeInfo, pool::PoolConnection, postgres::PgRow};
use time::format_description::well_known::Rfc3339;
use tokio::time::{Duration, Instant, timeout_at};

use crate::config::{ParamType, SqlConfig, SqlOperation};

pub struct Limits {
    pub max_rows: usize,
    pub max_bytes: usize,
    pub timeout_ms: u64,
}

pub struct Output {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub truncated: bool,
}

enum Bound {
    Text(Option<String>),
    Int(Option<i64>),
    Bool(Option<bool>),
    Date(Option<time::Date>),
}

/// Validate request params against the operation's declaration, in placeholder order.
fn bind_params(op: &SqlOperation, params: &Map<String, Value>) -> ApiResult<Vec<Bound>> {
    if let Some(unknown) = params.keys().find(|k| !op.params.iter().any(|p| &p.name == *k)) {
        return Err(ApiError::validation(format!("unknown parameter {unknown}")));
    }
    op.params
        .iter()
        .map(|p| {
            let v = params.get(&p.name).filter(|v| !v.is_null());
            if v.is_none() && p.required {
                return Err(ApiError::validation(format!("parameter {} is required", p.name)));
            }
            let wrong = || ApiError::validation(format!("parameter {} has the wrong type or range", p.name));
            Ok(match p.ty {
                ParamType::Text => Bound::Text(match v {
                    None => None,
                    Some(Value::String(s)) if s.chars().count() <= p.max_len.unwrap_or(0) => Some(s.clone()),
                    _ => return Err(wrong()),
                }),
                ParamType::Int => Bound::Int(match v {
                    None => None,
                    Some(x) => {
                        let n = x.as_i64().ok_or_else(wrong)?;
                        if p.min.is_some_and(|m| n < m) || p.max.is_some_and(|m| n > m) {
                            return Err(wrong());
                        }
                        Some(n)
                    }
                }),
                ParamType::Bool => Bound::Bool(match v {
                    None => None,
                    Some(x) => Some(x.as_bool().ok_or_else(wrong)?),
                }),
                ParamType::Date => Bound::Date(match v {
                    None => None,
                    Some(Value::String(s)) => Some(parse_date(s).ok_or_else(wrong)?),
                    _ => return Err(wrong()),
                }),
            })
        })
        .collect()
}

fn parse_date(s: &str) -> Option<time::Date> {
    let mut it = s.splitn(3, '-');
    let (y, m, d) = (
        it.next()?.parse().ok()?,
        it.next()?.parse::<u8>().ok()?,
        it.next()?.parse().ok()?,
    );
    time::Date::from_calendar_date(y, time::Month::try_from(m).ok()?, d).ok()
}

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
        let (opts, pid) = (self.pool.connect_options(), self.pid);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if let Ok(mut c) = <sqlx::PgConnection as sqlx::Connection>::connect_with(&opts).await {
                    let _ = sqlx::query("SELECT pg_cancel_backend($1)")
                        .bind(pid)
                        .execute(&mut c)
                        .await;
                    let _ = sqlx::Connection::close(c).await;
                }
            });
        }
    }
}

fn db_error(e: sqlx::Error) -> ApiError {
    if let sqlx::Error::Database(d) = &e {
        let code = d.code().map(|c| c.into_owned()).unwrap_or_default();
        tracing::warn!(sqlstate = %code, "sql resource statement failed");
        if code == "57014" {
            return ApiError::with_message(Code::UpstreamFailed, "The query exceeded its time limit.");
        }
        return ApiError::new(Code::UpstreamFailed);
    }
    ApiError::from(e)
}

pub async fn run(
    pool: &PgPool,
    cfg: &SqlConfig,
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
        clean: true,
    };
    let c = g
        .conn
        .as_mut()
        .ok_or_else(|| ApiError::internal("connection missing"))?;
    g.pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **c)
        .await
        .map_err(db_error)?;
    sqlx::raw_sql("BEGIN READ ONLY")
        .execute(&mut **c)
        .await
        .map_err(db_error)?;
    g.clean = false;
    // Both values are validated (integer, lowercase identifier), so formatting is safe here.
    let setup = format!(
        "SET LOCAL statement_timeout = {}; SET LOCAL search_path = {}",
        l.timeout_ms, cfg.schema
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(setup))
        .execute(&mut **c)
        .await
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
    let mut out = Output {
        columns: Vec::new(),
        rows: Vec::new(),
        truncated: false,
    };
    let mut bytes = 0usize;
    {
        let mut stream = q.fetch(&mut **c);
        loop {
            let next = timeout_at(deadline, stream.next()).await.map_err(|_| {
                ApiError::with_message(Code::UpstreamFailed, "The query exceeded its time limit.")
            })?;
            let Some(row) = next else { break };
            let row = row.map_err(db_error)?;
            if out.rows.len() == l.max_rows {
                out.truncated = true;
                break;
            }
            if out.columns.is_empty() {
                out.columns = row.columns().iter().map(|c| c.name().to_owned()).collect();
            }
            let cells = cells(&row)?;
            bytes += serde_json::to_string(&cells).map(|s| s.len()).unwrap_or(0);
            if bytes > l.max_bytes {
                out.truncated = true;
                break;
            }
            out.rows.push(cells);
        }
    }
    if !out.truncated {
        sqlx::raw_sql("ROLLBACK")
            .execute(&mut **c)
            .await
            .map_err(db_error)?;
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
