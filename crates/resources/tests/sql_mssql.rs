#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! SQL Server SQL resources against a real server. Gated: runs only when `MW_TEST_MSSQL_URL`
//! holds an ADO.NET connection string for a disposable server as an administrative login (it
//! creates the `mw_facts` database, the `facts` schema and the `mw_reader` login), for example
//! `server=tcp:127.0.0.1,55434;user=sa;password=...;TrustServerCertificate=true`. See
//! docs/SQL.md, "Running the engine tests".

mod common;

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use common::{env, unique};
use serde_json::{Value, json};

const READER: &str = "user=mw_reader;password=Reader-Dev-0nly!;database=mw_facts";

type Admin = tiberius::Client<tokio_util::compat::Compat<tokio::net::TcpStream>>;

async fn admin_client(admin: &str) -> Admin {
    use tokio_util::compat::TokioAsyncWriteCompatExt;
    let config = tiberius::Config::from_ado_string(admin).unwrap();
    let tcp = tokio::net::TcpStream::connect(config.get_addr()).await.unwrap();
    tiberius::Client::connect(config, tcp.compat_write())
        .await
        .unwrap()
}

/// Seed through tiberius directly as the admin login: a resource run always rolls back.
async fn seed(admin: &str) {
    let mut c = admin_client(admin).await;
    for sql in [
        "IF DB_ID('mw_facts') IS NULL CREATE DATABASE mw_facts",
        "USE mw_facts",
        "IF SCHEMA_ID('facts') IS NULL EXEC('CREATE SCHEMA facts')",
        "IF OBJECT_ID('facts.metrics') IS NULL CREATE TABLE facts.metrics (region NVARCHAR(32) NOT NULL,
            month DATE NOT NULL, visits BIGINT NOT NULL, rate FLOAT NOT NULL, amount DECIMAL(10,2) NOT NULL,
            is_forecast BIT NOT NULL, created DATETIME2 NOT NULL, stamped DATETIMEOFFSET NOT NULL)",
        "DELETE FROM facts.metrics",
        "INSERT INTO facts.metrics VALUES
            ('north', '2026-07-01', 12040, 0.025, 12.50, 0, '2026-07-01T09:30:00', '2026-07-01T09:30:00+00:00'),
            ('north', '2026-08-01', 13110, 0.026, 13.75, 0, '2026-08-01T09:30:00', '2026-08-01T09:30:00+00:00'),
            ('coast', '2026-07-01', 22100, 0.028, 20.00, 1, '2026-07-01T09:30:00', '2026-07-01T09:30:00+00:00')",
        "IF OBJECT_ID('facts.notes') IS NULL CREATE TABLE facts.notes (id INT IDENTITY PRIMARY KEY, note NVARCHAR(64))",
        "CREATE OR ALTER VIEW facts.v_metrics AS SELECT region, month, visits, rate, amount, is_forecast, created, stamped FROM facts.metrics",
        "IF SUSER_ID('mw_reader') IS NULL CREATE LOGIN mw_reader WITH PASSWORD = 'Reader-Dev-0nly!'",
        "IF USER_ID('mw_reader') IS NULL CREATE USER mw_reader FOR LOGIN mw_reader",
        "GRANT SELECT ON facts.v_metrics TO mw_reader",
    ] {
        c.simple_query(sql).await.unwrap().into_results().await.unwrap();
    }
}

fn ops() -> Value {
    json!([
        { "name": "by_region", "sql": "SELECT region, month, visits FROM facts.v_metrics WHERE region = @P1 ORDER BY month",
          "params": [{ "name": "region", "type": "text", "required": true, "max_len": 32 }] },
        { "name": "typed", "sql": "SELECT region, rate, amount, is_forecast, created, stamped FROM facts.v_metrics
                                   WHERE visits > @P1 AND is_forecast = @P2 AND month >= @P3 ORDER BY region, month",
          "params": [{ "name": "min_visits", "type": "int" }, { "name": "forecast", "type": "bool" },
                     { "name": "from", "type": "date" }] },
        { "name": "all_rows", "sql": "SELECT region, month FROM facts.v_metrics ORDER BY region, month", "max_rows": 2 },
        { "name": "base_table", "sql": "SELECT note FROM facts.notes" },
        { "name": "slow", "sql": "SELECT COUNT_BIG(*) AS n FROM sys.all_objects a CROSS JOIN sys.all_objects b CROSS JOIN sys.all_objects c WHERE a.object_id + b.object_id + c.object_id = 7" }
    ])
}

#[tokio::test]
async fn sqlserver_reads_are_typed_guarded_capped_and_timed() {
    let Ok(admin) = std::env::var("MW_TEST_MSSQL_URL") else {
        eprintln!("skipped: MW_TEST_MSSQL_URL is not set");
        return;
    };
    seed(&admin).await;
    let e = env(|_| {}).await;
    // The admin string with the reader's login and database in place of its own.
    let keep: Vec<&str> = admin
        .split(';')
        .filter(|kv| {
            let k = kv.split('=').next().unwrap_or("").trim().to_ascii_lowercase();
            !matches!(
                k.as_str(),
                "user" | "user id" | "uid" | "password" | "pwd" | "database" | "initial catalog"
            )
        })
        .collect();
    let reader = e.secret_value("mssql-reader", &format!("{};{READER}", keep.join(";")));
    let res = unique("ms");
    let config = json!({ "engine": "sqlserver", "database_url": reader, "schema": "facts", "timeout_ms": 300,
                         "operations": ops() });
    e.create_resource(&res, "sql", config).await;
    e.grant(&res, "sql.query").await;
    let path = |op: &str| format!("/_mw/api/v1/sql/{res}/{op}");

    let (s, v) = e
        .call(
            "POST",
            &path("by_region"),
            &[],
            json!({ "params": { "region": "north" } }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["rows"],
        json!([["north", "2026-07-01", 12040], ["north", "2026-08-01", 13110]])
    );

    let body = json!({ "params": { "min_visits": 12_000, "forecast": false, "from": "2026-07-01" } });
    let (s, v) = e.call("POST", &path("typed"), &[], body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["rows"][0],
        json!([
            "north",
            0.025,
            "12.50",
            false,
            "2026-07-01 9:30:00.0",
            "2026-07-01T09:30:00Z"
        ])
    );

    let (_, v) = e.call("POST", &path("all_rows"), &[], json!({})).await;
    assert_eq!(
        (v["rows"].as_array().map(Vec::len), &v["truncated"]),
        (Some(2), &json!(true))
    );

    let (s, _) = e.call("POST", &path("base_table"), &[], json!({})).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);

    let started = Instant::now();
    let (s, v) = e.call("POST", &path("slow"), &[], json!({})).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    assert!(started.elapsed() < Duration::from_secs(3));
    // The client stopped waiting and dropped the connection. Whether the server stops the
    // statement then is not promised (docs/SQL.md): record how long it kept running.
    let mut c = admin_client(&admin).await;
    let gone = Instant::now();
    let running = loop {
        let n: i32 = c
            .simple_query(
                "SELECT COUNT(*) FROM sys.dm_exec_requests r CROSS APPLY sys.dm_exec_sql_text(r.sql_handle) t
                  WHERE t.text LIKE '%CROSS JOIN sys.all_objects c%' AND r.session_id <> @@SPID",
            )
            .await
            .unwrap()
            .into_row()
            .await
            .unwrap()
            .and_then(|row| row.get(0))
            .unwrap_or(0);
        if n == 0 || gone.elapsed() > Duration::from_secs(5) {
            break n;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    eprintln!(
        "sys.dm_exec_requests after the timeout: {running} still running after {:?}",
        gone.elapsed()
    );

    // The connection pool still serves after a dropped (timed-out) connection.
    let (s, _) = e
        .call(
            "POST",
            &path("by_region"),
            &[],
            json!({ "params": { "region": "coast" } }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    let (s, v) = e
        .call(
            "GET",
            &format!("/api/v1/admin/resources/{res}/schema"),
            &[],
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["tables"][0]["name"], "v_metrics");
    assert_eq!(
        v["warnings"],
        json!([]),
        "a SELECT-only login has nothing to warn about"
    );

    let body = json!({ "operation": "by_region", "params": { "region": "coast" } });
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{res}/dry-run"),
            &[],
            body,
        )
        .await;
    assert_eq!(
        (s, &v["rows"]),
        (StatusCode::OK, &json!([["coast", "2026-07-01", 22100]])),
        "{v}"
    );
}
