//! Named SQL execution shared by every engine: typed parameter checks, the result shape, the
//! per-engine pool, and the effective limits. Each engine module runs the statement under its own
//! read-only guard (`statement.rs`, `lexer.rs`).

pub(crate) mod database_ref;
pub(crate) mod host;
mod lexer;
mod mssql;
mod mssql_pool;
mod mysql;
mod postgres;
mod refused;
pub mod schema;
pub mod statement;
mod tsql_keywords;

use std::{sync::Arc, time::Duration};

use kernel::{ApiError, ApiResult, Code, Kernel};
use serde_json::{Map, Value};
use sqlx::{
    ConnectOptions, MySqlPool, PgPool,
    mysql::{MySqlConnectOptions, MySqlPoolOptions},
    postgres::{PgConnectOptions, PgPoolOptions},
};

use crate::config::{Engine, ParamType, SqlConfig, SqlOperation};

/// Why a SQL Server resource is refused without `experimental_sqlserver`.
pub const SQLSERVER_FLAG: &str = "engine sqlserver is experimental (never run against a live server); it needs experimental_sqlserver in the server config";

/// SQL Server resources run only with `experimental_sqlserver`: checked on save, on a proposed
/// dry run, and whenever a pool is built.
pub fn engine_allowed(kernel: &Kernel, engine: Engine) -> Result<(), &'static str> {
    if engine == Engine::Sqlserver && !kernel.config.experimental_sqlserver {
        return Err(SQLSERVER_FLAG);
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub max_rows: usize,
    pub max_bytes: usize,
    pub timeout_ms: u64,
}

impl Limits {
    /// The operation's, then the resource's, values, each capped by the deployment limit.
    pub fn of(kernel: &Kernel, cfg: &SqlConfig, op: &SqlOperation) -> Self {
        let l = &kernel.config.limits;
        Self {
            max_rows: op
                .max_rows
                .or(cfg.max_rows)
                .unwrap_or(l.sql_max_rows)
                .min(l.sql_max_rows) as usize,
            max_bytes: usize::try_from(cfg.max_bytes.unwrap_or(l.sql_max_bytes).min(l.sql_max_bytes))
                .unwrap_or(usize::MAX),
            timeout_ms: cfg.timeout_ms.unwrap_or(l.sql_timeout_ms).min(l.sql_timeout_ms),
        }
    }
}

#[derive(Default)]
pub struct Output {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub truncated: bool,
}

impl Output {
    /// Add a row unless it passes the row or byte cap; `false` (and `truncated`) when it does.
    fn push(&mut self, cells: Vec<Value>, bytes: &mut usize, l: &Limits) -> bool {
        if self.rows.len() == l.max_rows {
            self.truncated = true;
            return false;
        }
        *bytes += serde_json::to_string(&cells).map(|s| s.len()).unwrap_or(0);
        if *bytes > l.max_bytes {
            self.truncated = true;
            return false;
        }
        self.rows.push(cells);
        true
    }
}

fn timed_out() -> ApiError {
    ApiError::with_message(Code::UpstreamFailed, "The query exceeded its time limit.")
}

/// One SQL resource revision's connections.
#[derive(Clone)]
pub enum Pool {
    Postgres(PgPool),
    Mysql(MySqlPool),
    Sqlserver(Arc<mssql_pool::Pool>),
}

impl Pool {
    pub async fn close(self) {
        match self {
            Self::Postgres(p) => p.close().await,
            Self::Mysql(p) => p.close().await,
            Self::Sqlserver(p) => p.close(),
        }
    }
}

/// Build a lazy pool for a SQL revision (it connects on first use), after checking the database
/// host (`host`). `max` bounds its connections. The credential and any parse error stay out of
/// logs and answers.
pub async fn connect(kernel: &Kernel, cfg: &SqlConfig, max: u32) -> Result<Pool, ApiError> {
    engine_allowed(kernel, cfg.engine).map_err(|why| {
        tracing::error!("SQL Server resource refused: experimental_sqlserver is off");
        ApiError::with_message(Code::Unavailable, why)
    })?;
    let acquire = Duration::from_secs(kernel.config.limits.resource_pool_acquire_secs);
    Ok(match cfg.engine {
        Engine::Postgres => Pool::Postgres(pg_pool(kernel, &cfg.database_url, max).await?),
        Engine::Mysql => {
            let secret = credential(kernel, &cfg.database_url).await?;
            let opts: MySqlConnectOptions = secret.expose().parse().map_err(|_| invalid_url())?;
            if opts.get_socket().is_none() {
                host::check_host(opts.get_host(), opts.get_port()).await?;
            }
            Pool::Mysql(
                MySqlPoolOptions::new()
                    .max_connections(max)
                    .acquire_timeout(acquire)
                    .idle_timeout(Duration::from_secs(300))
                    .connect_lazy_with(opts.disable_statement_logging()),
            )
        }
        Engine::Sqlserver => {
            let secret = credential(kernel, &cfg.database_url).await?;
            let config = mssql_pool::parse(secret.expose())?;
            Pool::Sqlserver(mssql_pool::Pool::new(config, max, acquire))
        }
    })
}

/// A lazy PostgreSQL pool for a SQL resource or a pgvector store, after the same host check.
/// A Unix socket is not a network address and is allowed.
pub async fn pg_pool(kernel: &Kernel, url: &kernel::secret::SecretRef, max: u32) -> Result<PgPool, ApiError> {
    let secret = credential(kernel, url).await?;
    let opts: PgConnectOptions = secret.expose().parse().map_err(|_| invalid_url())?;
    if opts.get_socket().is_none() {
        host::check_host(opts.get_host(), opts.get_port()).await?;
    }
    Ok(PgPoolOptions::new()
        .max_connections(max)
        .acquire_timeout(Duration::from_secs(
            kernel.config.limits.resource_pool_acquire_secs,
        ))
        .idle_timeout(Duration::from_secs(300))
        .connect_lazy_with(opts.disable_statement_logging()))
}

async fn credential(
    kernel: &Kernel,
    url: &kernel::secret::SecretRef,
) -> Result<kernel::secret::Secret, ApiError> {
    database_ref::resolve(url, kernel).await.map_err(|e| {
        tracing::error!(error = e, "resource credential unavailable");
        ApiError::new(Code::Unavailable)
    })
}

/// The parse error can echo the URL, so the answer is a fixed message.
fn invalid_url() -> ApiError {
    ApiError::internal("resource database URL is invalid")
}

/// Run one named operation on its engine.
pub async fn run(
    pool: &Pool,
    schema: &str,
    op: &SqlOperation,
    params: &Map<String, Value>,
    l: Limits,
) -> ApiResult<Output> {
    match pool {
        Pool::Postgres(p) => postgres::run(p, schema, op, params, l).await,
        Pool::Mysql(p) => mysql::run(p, schema, op, params, l).await,
        Pool::Sqlserver(p) => mssql::run(p, op, params, l).await,
    }
}

pub(crate) enum Bound {
    Text(Option<String>),
    Int(Option<i64>),
    Bool(Option<bool>),
    Date(Option<time::Date>),
}

/// Validate request params against the operation's declaration, in placeholder order.
pub(crate) fn bind_params(op: &SqlOperation, params: &Map<String, Value>) -> ApiResult<Vec<Bound>> {
    if let Some(unknown) = params.keys().find(|k| !op.params.iter().any(|p| &p.name == *k)) {
        return Err(ApiError::validation(format!("unknown parameter {unknown}"))
            .field(format!("/params/{}", crate::body::escape(unknown)))
            .fix("Remove this parameter; GET /_mw/api/v1/app lists each operation's params."));
    }
    op.params
        .iter()
        .map(|p| {
            let v = params.get(&p.name).filter(|v| !v.is_null());
            if v.is_none() && p.required {
                return Err(ApiError::validation(format!("parameter {} is required", p.name))
                    .field(format!("/params/{}", crate::body::escape(&p.name)))
                    .fix("Send this required parameter."));
            }
            let wrong = || {
                ApiError::validation(format!("parameter {} has the wrong type or range", p.name))
                    .field(format!("/params/{}", crate::body::escape(&p.name)))
                    .fix("Send a value of the parameter's declared type within its limits (see GET /_mw/api/v1/app).")
            };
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
