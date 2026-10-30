//! SQL Server: one batch sets `LOCK_TIMEOUT` and `XACT_ABORT` and opens a transaction, the
//! statement runs with `@P1..@Pn` bound in order, and the transaction is always rolled back.
//! SQL Server has no read-only transaction and no server-side statement time limit, so:
//! the login must hold only `SELECT` (schema browsing warns otherwise), statements are kept to
//! one read at save (`refused::refused`), and the time limit is enforced here: past the
//! deadline the client stops waiting and drops the connection. The server notices the closed
//! socket only when it next writes to it, so the login's limits and Resource Governor are the
//! server-side bound. A truncated or failed run drops its connection too; only a clean one is
//! reused.

use futures::StreamExt;
use kernel::{ApiError, ApiResult, Code};
use serde_json::{Map, Value};
use tiberius::{ColumnData, FromSql, Query, Row};
use time::format_description::well_known::Rfc3339;
use tokio::time::{Duration, Instant, timeout_at};

use super::{Bound, Limits, Output, bind_params, mssql_pool, timed_out};
use crate::config::SqlOperation;

/// Error 1222: the lock request time limit was exceeded.
fn db_error(e: tiberius::error::Error) -> ApiError {
    tracing::warn!(kind = %mssql_pool::kind(&e), "sql resource statement failed");
    match &e {
        tiberius::error::Error::Server(t) if t.code() == 1222 => timed_out(),
        _ => ApiError::new(Code::UpstreamFailed),
    }
}

/// The batch that opens each run. The value is a validated integer.
pub fn setup(timeout_ms: u64) -> String {
    format!(
        "SET LOCK_TIMEOUT {timeout_ms}; SET XACT_ABORT ON; SET IMPLICIT_TRANSACTIONS OFF; BEGIN TRANSACTION"
    )
}

pub const ROLLBACK: &str = "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION";

/// The statement with its parameters bound in placeholder order.
pub fn query(op: &SqlOperation, bound: Vec<Bound>) -> Query<'static> {
    let mut q = Query::new(op.sql.clone());
    for b in bound {
        match b {
            Bound::Text(v) => q.bind(v),
            Bound::Int(v) => q.bind(v),
            Bound::Bool(v) => q.bind(v),
            Bound::Date(v) => q.bind(ColumnData::Date(v.map(tds_date))),
        }
    }
    q
}

/// A date as TDS counts it: days since 0001-01-01.
fn tds_date(d: time::Date) -> tiberius::time::Date {
    let epoch = time::Date::MIN.replace_year(1).unwrap_or(time::Date::MIN);
    let days = (d.to_julian_day() - epoch.to_julian_day()).max(0);
    tiberius::time::Date::new(u32::try_from(days).unwrap_or(0))
}

pub async fn run(
    pool: &std::sync::Arc<mssql_pool::Pool>,
    op: &SqlOperation,
    params: &Map<String, Value>,
    l: Limits,
) -> ApiResult<Output> {
    let bound = bind_params(op, params)?;
    let mut conn = pool.acquire().await?;
    let deadline = Instant::now() + Duration::from_millis(l.timeout_ms + 250);
    let work = async {
        let c = &mut conn.client;
        c.simple_query(setup(l.timeout_ms))
            .await
            .map_err(db_error)?
            .into_results()
            .await
            .map_err(db_error)?;
        let mut out = Output::default();
        let mut bytes = 0usize;
        let mut drained = true;
        {
            let mut rows = query(op, bound)
                .query(c)
                .await
                .map_err(db_error)?
                .into_row_stream();
            while let Some(row) = rows.next().await {
                let row = row.map_err(db_error)?;
                // Only the first result set is read; a second one leaves the stream undrained.
                if row.result_index() > 0 {
                    drained = false;
                    break;
                }
                if out.columns.is_empty() {
                    out.columns = row.columns().iter().map(|c| c.name().to_owned()).collect();
                }
                if !out.push(cells(&row)?, &mut bytes, &l) {
                    drained = false;
                    break;
                }
            }
        }
        if drained {
            c.simple_query(ROLLBACK)
                .await
                .map_err(db_error)?
                .into_results()
                .await
                .map_err(db_error)?;
        }
        Ok::<_, ApiError>((out, drained))
    };
    let (out, drained) = timeout_at(deadline, work).await.map_err(|_| timed_out())??;
    if drained {
        conn.release();
    }
    Ok(out)
}

fn cells(row: &Row) -> ApiResult<Vec<Value>> {
    row.cells()
        .map(|(col, data)| {
            cell(data).map_err(|ty| {
                ApiError::internal(format!("unsupported column type {ty} ({:?})", col.column_type()))
            })
        })
        .collect()
}

/// One value as JSON (see docs/SQL.md, "Value mapping"). The error names the type only.
pub fn cell(data: &ColumnData<'static>) -> Result<Value, &'static str> {
    let conv = |name: &'static str| move |_| name;
    Ok(match data {
        ColumnData::U8(v) => v.map(Value::from).unwrap_or(Value::Null),
        ColumnData::I16(v) => v.map(Value::from).unwrap_or(Value::Null),
        ColumnData::I32(v) => v.map(Value::from).unwrap_or(Value::Null),
        ColumnData::I64(v) => v.map(Value::from).unwrap_or(Value::Null),
        ColumnData::F32(v) => v.map(Value::from).unwrap_or(Value::Null),
        ColumnData::F64(v) => v.map(Value::from).unwrap_or(Value::Null),
        ColumnData::Bit(v) => v.map(Value::from).unwrap_or(Value::Null),
        ColumnData::String(v) => v.as_deref().map(Value::from).unwrap_or(Value::Null),
        ColumnData::Guid(v) => v.map(|g| Value::from(g.to_string())).unwrap_or(Value::Null),
        // Exact decimal text: a JSON number would lose precision.
        // tiberius prints scale 0 as "1234.0"; a whole number has no fraction.
        ColumnData::Numeric(v) => v
            .map(|n| match n.scale() {
                0 => Value::from(n.value().to_string()),
                _ => Value::from(n.to_string()),
            })
            .unwrap_or(Value::Null),
        ColumnData::Date(_) => time::Date::from_sql(data)
            .map_err(conv("date"))?
            .map(|d| Value::from(d.to_string()))
            .unwrap_or(Value::Null),
        ColumnData::Time(_) => time::Time::from_sql(data)
            .map_err(conv("time"))?
            .map(|t| Value::from(t.to_string()))
            .unwrap_or(Value::Null),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            time::PrimitiveDateTime::from_sql(data)
                .map_err(conv("datetime"))?
                .map(|t| Value::from(t.to_string()))
                .unwrap_or(Value::Null)
        }
        ColumnData::DateTimeOffset(_) => time::OffsetDateTime::from_sql(data)
            .map_err(conv("datetimeoffset"))?
            .and_then(|t| t.format(&Rfc3339).ok())
            .map(Value::from)
            .unwrap_or(Value::Null),
        // Cast binary and xml to text in the approved view.
        ColumnData::Binary(_) => return Err("binary"),
        ColumnData::Xml(_) => return Err("xml"),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tiberius::{
        numeric::Numeric,
        time::{DateTime2, DateTimeOffset},
    };

    use super::*;
    use crate::config::{ParamType, SqlParam};

    #[test]
    fn values_map_to_json() {
        let date = time::Date::from_calendar_date(2026, time::Month::July, 1).expect("date");
        let dt = time::PrimitiveDateTime::new(date, time::Time::from_hms(9, 30, 0).expect("time"));
        // 09:30 in 100 ns increments at scale 7.
        let dt2 = DateTime2::new(tds_date(date), tiberius::time::Time::new(342_000_000_000, 7));
        let cases: Vec<(ColumnData<'static>, Value)> = vec![
            (ColumnData::U8(Some(7)), json!(7)),
            (
                ColumnData::I64(Some(-9_007_199_254_740_993)),
                json!(-9_007_199_254_740_993_i64),
            ),
            (ColumnData::F64(Some(0.25)), json!(0.25)),
            (ColumnData::Bit(Some(true)), json!(true)),
            (ColumnData::String(Some("north".into())), json!("north")),
            (ColumnData::I32(None), Value::Null),
            (
                ColumnData::Numeric(Some(Numeric::new_with_scale(123_456, 2))),
                json!("1234.56"),
            ),
            (
                ColumnData::Numeric(Some(Numeric::new_with_scale(-1234, 0))),
                json!("-1234"),
            ),
            (ColumnData::Date(Some(tds_date(date))), json!("2026-07-01")),
            (ColumnData::DateTime2(Some(dt2)), json!(dt.to_string())),
            (
                ColumnData::DateTimeOffset(Some(DateTimeOffset::new(dt2, 0))),
                json!("2026-07-01T09:30:00Z"),
            ),
        ];
        for (data, want) in cases {
            assert_eq!(cell(&data), Ok(want), "{data:?}");
        }
        assert_eq!(cell(&ColumnData::Binary(Some(vec![1u8].into()))), Err("binary"));
    }

    #[test]
    fn statements_bind_every_declared_parameter() {
        let p = |name: &str, ty| SqlParam {
            name: name.into(),
            ty,
            required: false,
            max_len: Some(10),
            min: None,
            max: None,
        };
        let op = SqlOperation {
            name: "q".into(),
            description: None,
            sql: "SELECT a FROM facts.t WHERE r = @P1 AND n > @P2 AND f = @P3 AND d = @P4".into(),
            params: vec![
                p("r", ParamType::Text),
                p("n", ParamType::Int),
                p("f", ParamType::Bool),
                p("d", ParamType::Date),
            ],
            max_rows: None,
        };
        let params = json!({ "r": "north", "n": 3, "f": true, "d": "2026-07-01" });
        let bound = bind_params(&op, params.as_object().expect("object")).expect("bound");
        assert_eq!(query(&op, bound).param_count(), 4);
        assert!(setup(1500).starts_with("SET LOCK_TIMEOUT 1500;"));
    }
}
