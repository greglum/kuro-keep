//! Operator schema browsing: tables and views with their columns and types in the resource's
//! schema, read from `information_schema` through the same guarded run as any operation (read
//! only, timed, capped), so it sees only what the resource login may see. For SQL Server it also
//! lists permissions beyond reading that the login holds, as warnings.

use serde_json::{Map, Value, json};

use super::{Output, Pool};
use crate::config::{Engine, ParamType, SqlOperation, SqlParam};

pub const MAX_TABLES: usize = 200;
pub const MAX_COLUMNS: usize = 200;
/// Column rows read at most; a schema past this is answered `truncated`.
pub const MAX_ROWS: usize = 5_000;

fn op(name: &str, sql: &str) -> SqlOperation {
    SqlOperation {
        name: name.into(),
        description: None,
        sql: sql.into(),
        params: vec![SqlParam {
            name: "schema".into(),
            ty: ParamType::Text,
            required: true,
            max_len: Some(63),
            min: None,
            max: None,
        }],
        max_rows: None,
    }
}

/// Rows of (table, table type, column, column type, nullable) in table and column order.
pub fn columns_op(engine: Engine) -> SqlOperation {
    let sql = match engine {
        Engine::Postgres => {
            "SELECT c.table_name::text, t.table_type::text, c.column_name::text, c.data_type::text, c.is_nullable::text
               FROM information_schema.columns c
               JOIN information_schema.tables t ON t.table_schema = c.table_schema AND t.table_name = c.table_name
              WHERE c.table_schema = $1 ORDER BY c.table_name, c.ordinal_position"
        }
        Engine::Mysql => {
            "SELECT CAST(c.TABLE_NAME AS CHAR), CAST(t.TABLE_TYPE AS CHAR), CAST(c.COLUMN_NAME AS CHAR),
                    CAST(c.COLUMN_TYPE AS CHAR), CAST(c.IS_NULLABLE AS CHAR)
               FROM information_schema.COLUMNS c
               JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME
              WHERE c.TABLE_SCHEMA = ? ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION"
        }
        Engine::Sqlserver => {
            "SELECT c.TABLE_NAME, t.TABLE_TYPE, c.COLUMN_NAME, c.DATA_TYPE, c.IS_NULLABLE
               FROM INFORMATION_SCHEMA.COLUMNS c
               JOIN INFORMATION_SCHEMA.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME
              WHERE c.TABLE_SCHEMA = @P1 ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION"
        }
    };
    op("schema_columns", sql)
}

/// SQL Server: the login's own database and schema permissions.
pub fn permissions_op() -> SqlOperation {
    op(
        "schema_permissions",
        "SELECT permission_name FROM fn_my_permissions(NULL, 'DATABASE')
         UNION SELECT permission_name FROM fn_my_permissions(@P1, 'SCHEMA')",
    )
}

/// Permissions that let a login change data or objects: a SQL Server resource login should hold none.
pub fn write_permissions(out: &Output) -> Vec<String> {
    let mut found: Vec<String> = out
        .rows
        .iter()
        .filter_map(|r| r.first().and_then(Value::as_str))
        .filter(|p| {
            matches!(
                *p,
                "INSERT" | "UPDATE" | "DELETE" | "EXECUTE" | "CONTROL" | "TAKE OWNERSHIP" | "IMPERSONATE"
            ) || p.starts_with("ALTER")
                || p.starts_with("CREATE")
        })
        .map(str::to_owned)
        .collect();
    found.sort();
    found.dedup();
    found
}

/// Group column rows into tables, capped at [`MAX_TABLES`] and [`MAX_COLUMNS`] per table.
pub fn group(out: &Output) -> (Vec<Value>, bool) {
    let mut truncated = out.truncated;
    let mut tables: Vec<Map<String, Value>> = Vec::new();
    for r in &out.rows {
        let text = |i: usize| r.get(i).and_then(Value::as_str).unwrap_or_default();
        let name = text(0);
        if tables.last().is_none_or(|t| t["name"] != name) {
            if tables.len() == MAX_TABLES {
                truncated = true;
                break;
            }
            let kind = match text(1) {
                "BASE TABLE" => "table".to_owned(),
                "VIEW" | "SYSTEM VIEW" => "view".to_owned(),
                other => other.to_ascii_lowercase(),
            };
            let mut t = Map::new();
            t.insert("name".into(), json!(name));
            t.insert("kind".into(), json!(kind));
            t.insert("columns".into(), json!([]));
            tables.push(t);
        }
        if let Some(Value::Array(cols)) = tables.last_mut().and_then(|t| t.get_mut("columns")) {
            if cols.len() == MAX_COLUMNS {
                truncated = true;
                continue;
            }
            cols.push(json!({ "name": text(2), "type": text(3), "nullable": text(4) == "YES" }));
        }
    }
    (tables.into_iter().map(Value::Object).collect(), truncated)
}

/// The whole browse answer for one pool.
pub async fn browse(
    pool: &Pool,
    engine: Engine,
    schema: &str,
    limits: super::Limits,
) -> kernel::ApiResult<Value> {
    let params: Map<String, Value> = [("schema".to_owned(), json!(schema))].into_iter().collect();
    let out = super::run(pool, schema, &columns_op(engine), &params, limits).await?;
    let (tables, truncated) = group(&out);
    let warnings: Vec<String> = if engine == Engine::Sqlserver {
        let perms = super::run(pool, schema, &permissions_op(), &params, limits).await?;
        write_permissions(&perms)
            .into_iter()
            .map(|p| format!("the login holds {p}; a SQL Server resource login should hold only SELECT"))
            .collect()
    } else {
        Vec::new()
    };
    Ok(json!({
        "engine": engine.as_str(),
        "schema": schema,
        "tables": tables,
        "truncated": truncated,
        "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(rows: &[[&str; 5]]) -> Output {
        Output {
            columns: Vec::new(),
            rows: rows
                .iter()
                .map(|r| r.iter().map(|s| json!(s)).collect())
                .collect(),
            truncated: false,
        }
    }

    #[test]
    fn rows_group_into_tables_and_flag_writes() {
        let out = rows(&[
            ["v_metrics", "VIEW", "region", "text", "YES"],
            ["v_metrics", "VIEW", "visits", "integer", "NO"],
            ["notes", "BASE TABLE", "note", "varchar(64)", "YES"],
        ]);
        let (tables, truncated) = group(&out);
        assert!(!truncated);
        assert_eq!(
            tables,
            vec![
                json!({ "name": "v_metrics", "kind": "view", "columns": [
                    { "name": "region", "type": "text", "nullable": true },
                    { "name": "visits", "type": "integer", "nullable": false }] }),
                json!({ "name": "notes", "kind": "table", "columns": [
                    { "name": "note", "type": "varchar(64)", "nullable": true }] }),
            ]
        );
        let many: Vec<[String; 5]> = (0..=MAX_TABLES)
            .map(|i| {
                [
                    format!("t{i:03}"),
                    "VIEW".into(),
                    "c".into(),
                    "int".into(),
                    "NO".into(),
                ]
            })
            .collect();
        let refs: Vec<[&str; 5]> = many.iter().map(|r| r.each_ref().map(String::as_str)).collect();
        let (tables, truncated) = group(&rows(&refs));
        assert_eq!((tables.len(), truncated), (MAX_TABLES, true));

        let perms = Output {
            columns: Vec::new(),
            rows: ["CONNECT", "SELECT", "INSERT", "ALTER ANY SCHEMA", "SHOWPLAN"]
                .iter()
                .map(|p| vec![json!(p)])
                .collect(),
            truncated: false,
        };
        assert_eq!(write_permissions(&perms), ["ALTER ANY SCHEMA", "INSERT"]);
    }
}
