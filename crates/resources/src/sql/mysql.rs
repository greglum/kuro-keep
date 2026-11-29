//! MySQL and MariaDB: the session statement limit (`MAX_EXECUTION_TIME` on MySQL,
//! `max_statement_time` on MariaDB, chosen from `VERSION()` on each run), the InnoDB lock wait
//! limit and UTC, the resource schema as the default database, then `START TRANSACTION READ
//! ONLY`, the statement with `?` parameters bound in order, and a rollback. The whole run,
//! setup included, is bounded by the client deadline. `READ ONLY` does not stop DDL (MySQL
//! commits it first), so operations are limited to one query at save (`refused::refused`).
//!
//! Cancellation mirrors PostgreSQL: a run that is dropped, hits its deadline or truncates closes
//! its connection and sends `KILL QUERY <connection id>` over a fresh connection as the same
//! login (a login may kill its own threads), abandoned after `CANCEL_TIMEOUT`. The session
//! limit is the backstop.

use futures::StreamExt;
use kernel::{ApiError, ApiResult, Code};
use serde_json::{Map, Value};
use sqlx::{
    Column, MySql, MySqlPool, Row, TypeInfo,
    mysql::{MySqlDatabaseError, MySqlRow},
    pool::PoolConnection,
};
use time::format_description::well_known::Rfc3339;
use tokio::time::{Duration, Instant, timeout_at};

use super::{Bound, Limits, Output, bind_params, timed_out};
use crate::config::SqlOperation;

/// Longest a `KILL QUERY`, connect included, may take before it is abandoned.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

struct Guard {
    pool: MySqlPool,
    id: u64,
    conn: Option<PoolConnection<MySql>>,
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
        if self.id == 0 {
            return;
        }
        let (opts, id) = (self.pool.connect_options(), self.id);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(tokio::time::timeout(CANCEL_TIMEOUT, async move {
                if let Ok(mut c) = <sqlx::MySqlConnection as sqlx::Connection>::connect_with(&opts).await {
                    // `id` is the server's own integer connection id.
                    let kill = format!("KILL QUERY {id}");
                    let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(kill)).execute(&mut c).await;
                    let _ = sqlx::Connection::close(c).await;
                }
            }));
        }
    }
}

/// MySQL 3024 (or 1028 when a sort is cut short) and MariaDB 1969: the statement time limit;
/// 1205: lock wait; 1317: interrupted by `KILL QUERY`.
fn db_error(e: sqlx::Error) -> ApiError {
    if let sqlx::Error::Database(d) = &e {
        let number = d
            .try_downcast_ref::<MySqlDatabaseError>()
            .map_or(0, |m| m.number());
        tracing::warn!(error_number = number, "sql resource statement failed");
        if matches!(number, 3024 | 1028 | 1969 | 1205 | 1317) {
            return timed_out();
        }
        return ApiError::new(Code::UpstreamFailed);
    }
    ApiError::from(e)
}

/// The `sql_mode` every run uses (see `setup`).
const SQL_MODE: &str = "ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION,PIPES_AS_CONCAT";

/// The session settings for one run. Both values are validated (an integer, a lowercase
/// identifier), so formatting them is safe. `sql_mode` is pinned to the quoting the statement
/// lexer assumes (no `ANSI_QUOTES`, so `"..."` is a string; no `NO_BACKSLASH_ESCAPES`) and to no
/// combination mode (`ANSI`, MariaDB's `ORACLE`): MySQL 8's default modes without those, plus
/// `PIPES_AS_CONCAT`, which sqlx sets at connect. MariaDB 11 takes the same list. `time_zone` is set again each run (sqlx sets it at
/// connect) so a `TIMESTAMP` always arrives in UTC; operations cannot run `SET`, `:=`, `INTO` or `@` variables
/// (`refused::refused`), and MySQL has no SQL statement that clears user variables.
pub fn setup(mariadb: bool, timeout_ms: u64, schema: &str) -> [String; 2] {
    let lock_secs = timeout_ms.div_ceil(1000).max(1);
    let limit = if mariadb {
        format!("max_statement_time = {:.3}", timeout_ms as f64 / 1000.0)
    } else {
        format!("MAX_EXECUTION_TIME = {timeout_ms}")
    };
    [
        format!(
            "SET SESSION {limit}, SESSION innodb_lock_wait_timeout = {lock_secs}, SESSION time_zone = '+00:00', SESSION sql_mode = '{SQL_MODE}'"
        ),
        format!("USE `{schema}`"),
    ]
}

pub async fn run(
    pool: &MySqlPool,
    schema: &str,
    op: &SqlOperation,
    params: &Map<String, Value>,
    l: Limits,
) -> ApiResult<Output> {
    let bound = bind_params(op, params)?;
    let conn = pool.acquire().await.map_err(|e| match e {
        sqlx::Error::PoolTimedOut => ApiError::new(Code::Overloaded),
        other => db_error(other),
    })?;
    let deadline = Instant::now() + Duration::from_millis(l.timeout_ms + 250);
    // Not clean until the rollback: a run cut short anywhere, setup included, drops its
    // connection (and kills its statement once the connection id is known).
    let mut g = Guard {
        pool: pool.clone(),
        id: 0,
        conn: Some(conn),
        clean: false,
    };
    let c = g
        .conn
        .as_mut()
        .ok_or_else(|| ApiError::internal("connection missing"))?;
    // Setup runs under the run's deadline too: a server that accepts the connection and then
    // stalls must not hold the request past its time limit.
    let ident = sqlx::query_as("SELECT CAST(CONNECTION_ID() AS UNSIGNED), VERSION()").fetch_one(&mut **c);
    let (id, version): (u64, String) = timeout_at(deadline, ident)
        .await
        .map_err(|_| timed_out())?
        .map_err(db_error)?;
    g.id = id;
    let c = g
        .conn
        .as_mut()
        .ok_or_else(|| ApiError::internal("connection missing"))?;
    let setup_run = async {
        for stmt in setup(version.contains("MariaDB"), l.timeout_ms, schema) {
            sqlx::raw_sql(sqlx::AssertSqlSafe(stmt)).execute(&mut **c).await?;
        }
        sqlx::raw_sql("START TRANSACTION READ ONLY")
            .execute(&mut **c)
            .await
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
            let cells = (0..row.len())
                .map(|i| cell(&row, i))
                .collect::<ApiResult<Vec<_>>>()?;
            if !out.push(cells, &mut bytes, &l) {
                break;
            }
        }
    }
    if !out.truncated {
        timeout_at(deadline, sqlx::raw_sql("ROLLBACK").execute(&mut **c))
            .await
            .map_err(|_| timed_out())?
            .map_err(db_error)?;
        g.clean = true;
    }
    Ok(out)
}

/// One cell as JSON, by the column's type name (see docs/SQL.md, "Value mapping").
fn cell(row: &MySqlRow, i: usize) -> ApiResult<Value> {
    let ty = row.column(i).type_info().name().to_owned();
    let bad = |e: sqlx::Error| {
        ApiError::internal(format!(
            "cannot decode {ty} column: {}",
            crate::state::db_kind(&e)
        ))
    };
    let v = match ty.as_str() {
        "NULL" => Ok(None),
        "BOOLEAN" => row.try_get::<Option<bool>, _>(i).map(|v| v.map(Value::from)),
        "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => {
            row.try_get::<Option<i64>, _>(i).map(|v| v.map(Value::from))
        }
        "TINYINT UNSIGNED" | "SMALLINT UNSIGNED" | "MEDIUMINT UNSIGNED" | "INT UNSIGNED"
        | "BIGINT UNSIGNED" => row.try_get::<Option<u64>, _>(i).map(|v| v.map(Value::from)),
        "FLOAT" => row.try_get::<Option<f32>, _>(i).map(|v| v.map(Value::from)),
        "DOUBLE" => row.try_get::<Option<f64>, _>(i).map(|v| v.map(Value::from)),
        // Exact decimal text: a JSON number would lose precision.
        "DECIMAL" | "SET" => row
            .try_get_unchecked::<Option<String>, _>(i)
            .map(|v| v.map(Value::from)),
        "CHAR" | "VARCHAR" | "TEXT" | "TINYTEXT" | "MEDIUMTEXT" | "LONGTEXT" | "ENUM" => {
            row.try_get::<Option<String>, _>(i).map(|v| v.map(Value::from))
        }
        "JSON" => row.try_get::<Option<Value>, _>(i),
        "DATE" => row
            .try_get::<Option<time::Date>, _>(i)
            .map(|v| v.map(|d| Value::from(d.to_string()))),
        "DATETIME" => row
            .try_get::<Option<time::PrimitiveDateTime>, _>(i)
            .map(|v| v.map(|t| Value::from(t.to_string()))),
        // sqlx sets the session time zone to UTC, so a TIMESTAMP arrives in UTC.
        "TIMESTAMP" => row
            .try_get::<Option<time::OffsetDateTime>, _>(i)
            .map(|v| v.and_then(|t| t.format(&Rfc3339).ok()).map(Value::from)),
        "TIME" => row
            .try_get::<Option<time::Time>, _>(i)
            .map(|v| v.map(|t| Value::from(t.to_string()))),
        // Binary, BIT, YEAR, GEOMETRY: cast in the approved view.
        _ => return Err(ApiError::internal(format!("unsupported column type {ty}"))),
    };
    Ok(v.map_err(bad)?.unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_picks_the_engine_limit() {
        assert_eq!(
            setup(false, 1500, "facts"),
            [
                "SET SESSION MAX_EXECUTION_TIME = 1500, SESSION innodb_lock_wait_timeout = 2, SESSION time_zone = '+00:00', SESSION sql_mode = 'ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION,PIPES_AS_CONCAT'",
                "USE `facts`"
            ]
        );
        assert_eq!(
            setup(true, 300, "facts")[0],
            "SET SESSION max_statement_time = 0.300, SESSION innodb_lock_wait_timeout = 1, SESSION time_zone = '+00:00', SESSION sql_mode = 'ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION,PIPES_AS_CONCAT'"
        );
    }
}
