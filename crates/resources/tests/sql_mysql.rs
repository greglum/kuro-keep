#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! MySQL SQL resources against a real server. Gated: runs only when `MW_TEST_MYSQL_URL` names
//! a disposable server as an administrative login (it creates `mw_facts` and the `mw_reader`
//! login), for example `mysql://root:dev-root-only@127.0.0.1:55433/mysql`. See docs/SQL.md,
//! "Running the engine tests".

mod common;

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use common::{env, unique};
use serde_json::{Value, json};
use sqlx::{MySqlPool, mysql::MySqlPoolOptions};

const READER_PASSWORD: &str = "reader-dev-only";

fn admin_url() -> Option<url::Url> {
    let raw = std::env::var("MW_TEST_MYSQL_URL").ok()?;
    Some(url::Url::parse(&raw).expect("MW_TEST_MYSQL_URL must be a URL"))
}

async fn seed(admin: &url::Url) -> MySqlPool {
    let pool = MySqlPoolOptions::new()
        .max_connections(2)
        .connect(admin.as_str())
        .await
        .expect("connect to MW_TEST_MYSQL_URL");
    let statements = [
        "CREATE DATABASE IF NOT EXISTS mw_facts",
        "CREATE TABLE IF NOT EXISTS mw_facts.metrics (region VARCHAR(32) NOT NULL, month DATE NOT NULL,
            visits BIGINT NOT NULL, signups INT UNSIGNED NOT NULL, rate DOUBLE NOT NULL, amount DECIMAL(10,2) NOT NULL,
            is_forecast TINYINT(1) NOT NULL, created DATETIME NOT NULL, stamped TIMESTAMP NOT NULL, meta JSON NULL,
            PRIMARY KEY (region, month))",
        "DELETE FROM mw_facts.metrics",
        "INSERT INTO mw_facts.metrics VALUES
            ('north', '2026-07-01', 12040, 301, 0.025, 12.50, 0, '2026-07-01 09:30:00', '2026-07-01 09:30:00', '{\"tier\": 1}'),
            ('north', '2026-08-01', 13110, 342, 0.026, 13.75, 0, '2026-08-01 09:30:00', '2026-08-01 09:30:00', NULL),
            ('coast', '2026-07-01', 22100, 610, 0.028, 20.00, 1, '2026-07-01 09:30:00', '2026-07-01 09:30:00', NULL)",
        "CREATE TABLE IF NOT EXISTS mw_facts.notes (id INT AUTO_INCREMENT PRIMARY KEY, note VARCHAR(64) NOT NULL)",
        "DELETE FROM mw_facts.notes",
        "INSERT INTO mw_facts.notes (note) VALUES ('x')",
        "CREATE TABLE IF NOT EXISTS mw_facts.big (n INT NOT NULL)",
        "DELETE FROM mw_facts.big",
        "INSERT INTO mw_facts.big (n) WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 1000) SELECT n FROM r",
        "CREATE OR REPLACE VIEW mw_facts.v_metrics AS SELECT region, month, visits, signups, rate, amount, is_forecast,
            created, stamped, meta FROM mw_facts.metrics",
        "CREATE USER IF NOT EXISTS 'mw_reader'@'%' IDENTIFIED BY 'reader-dev-only'",
        "GRANT SELECT ON mw_facts.v_metrics TO 'mw_reader'@'%'",
        // A function that writes, called from a plain SELECT: the statement rules pass it, so
        // only READ ONLY stops it. Binary logging needs this to create a function that writes.
        "SET GLOBAL log_bin_trust_function_creators = 1",
        "DROP FUNCTION IF EXISTS mw_facts.add_note",
        "CREATE FUNCTION mw_facts.add_note(n VARCHAR(64)) RETURNS INT NOT DETERMINISTIC MODIFIES SQL DATA
            BEGIN INSERT INTO mw_facts.notes (note) VALUES (n); RETURN 1; END",
    ];
    for sql in statements {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .expect(sql);
    }
    pool
}

fn url_as(admin: &url::Url, user: Option<(&str, &str)>) -> String {
    let mut u = admin.clone();
    if let Some((name, pw)) = user {
        u.set_username(name).unwrap();
        u.set_password(Some(pw)).unwrap();
    }
    u.set_path("mw_facts");
    u.to_string()
}

/// The operations. MariaDB's `JSON` is a `LONGTEXT` that sqlx reports as a binary `BLOB`, so
/// there it is cast to text, as an approved view would.
fn ops(mariadb: bool) -> Value {
    let meta = if mariadb {
        "CAST(meta AS CHAR) AS meta"
    } else {
        "meta"
    };
    json!([
        { "name": "by_region", "sql": "SELECT region, month, visits FROM v_metrics WHERE region = ? ORDER BY month",
          "params": [{ "name": "region", "type": "text", "required": true, "max_len": 32 }] },
        { "name": "typed", "sql": format!("SELECT region, signups, rate, amount, is_forecast, created, stamped, {meta}
                                   FROM v_metrics WHERE visits > ? AND is_forecast = ? AND month >= ? ORDER BY region, month"),
          "params": [{ "name": "min_visits", "type": "int", "min": 0 }, { "name": "forecast", "type": "bool" },
                     { "name": "from", "type": "date" }] },
        { "name": "all_rows", "sql": "SELECT region, month FROM v_metrics ORDER BY region, month", "max_rows": 2 },
        { "name": "base_table", "sql": "SELECT note FROM notes" },
        { "name": "write_note", "sql": "SELECT add_note(?) AS n",
          "params": [{ "name": "note", "type": "text", "required": true, "max_len": 64 }] },
        { "name": "slow", "sql": "SELECT COUNT(*) AS n FROM big a, big b, big c WHERE a.n + b.n + c.n = 3001" },
        { "name": "loose_group", "sql": "SELECT region, month FROM metrics GROUP BY region" },
        { "name": "quoting", "sql": "SELECT \"a\\\"b\" AS q, 'c\\'d' AS r, 'e' || 'f' AS s" }
    ])
}

#[tokio::test]
async fn mysql_reads_are_typed_guarded_capped_and_timed() {
    let Some(admin) = admin_url() else {
        eprintln!("skipped: MW_TEST_MYSQL_URL is not set");
        return;
    };
    let db = seed(&admin).await;
    let version: String = sqlx::query_scalar("SELECT VERSION()")
        .fetch_one(&db)
        .await
        .unwrap();
    let mariadb = version.contains("MariaDB");
    let e = env(|_| {}).await;
    let reader = e.secret_value(
        "mysql-reader",
        &url_as(&admin, Some(("mw_reader", READER_PASSWORD))),
    );
    let owner = e.secret_value("mysql-owner", &url_as(&admin, None));
    let cfg = |url: &str, max_bytes: u64| {
        json!({ "engine": "mysql", "database_url": url, "schema": "mw_facts", "timeout_ms": 300,
                "max_bytes": max_bytes, "operations": ops(mariadb) })
    };
    let (res, own) = (unique("my"), unique("myo"));
    e.create_resource(&res, "sql", cfg(&reader, 1 << 20)).await;
    e.create_resource(&own, "sql", cfg(&owner, 1 << 20)).await;
    e.grant(&res, "sql.query").await;
    e.grant(&own, "sql.query").await;
    let path = |r: &str, op: &str| format!("/_mw/api/v1/sql/{r}/{op}");

    // Each run pins `sql_mode` to the quoting the statement lexer assumes, whatever the server
    // default: `"..."` is a string, a backslash escapes, and `||` concatenates.
    let mode = |m: &'static str| sqlx::query(m).execute(&db);
    mode("SET GLOBAL sql_mode = 'ANSI_QUOTES,NO_BACKSLASH_ESCAPES'")
        .await
        .unwrap();
    let (s, v) = e.call("POST", &path(&res, "quoting"), &[], json!({})).await;
    // ...and `ONLY_FULL_GROUP_BY` holds although that server default drops it. Through the owner
    // login on the base table: MariaDB 11.8 does not apply the mode through a merged view.
    let (sg, vg) = e.call("POST", &path(&own, "loose_group"), &[], json!({})).await;
    mode("SET GLOBAL sql_mode = DEFAULT").await.unwrap();
    assert_eq!(sg, StatusCode::BAD_GATEWAY, "{vg}");
    assert_eq!(
        (s, &v["rows"]),
        (StatusCode::OK, &json!([["a\"b", "c'd", "ef"]])),
        "{v}"
    );

    // Bound text: an injection attempt is a value.
    let (s, v) = e
        .call(
            "POST",
            &path(&res, "by_region"),
            &[],
            json!({ "params": { "region": "north" } }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["rows"],
        json!([["north", "2026-07-01", 12040], ["north", "2026-08-01", 13110]])
    );
    let (_, v) = e
        .call(
            "POST",
            &path(&res, "by_region"),
            &[],
            json!({ "params": { "region": "north' OR '1'='1" } }),
        )
        .await;
    assert_eq!(v["rows"], json!([]));

    // Every parameter type binds; every column type maps.
    let body = json!({ "params": { "min_visits": 12_000, "forecast": false, "from": "2026-07-01" } });
    let (s, v) = e.call("POST", &path(&res, "typed"), &[], body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let meta = if mariadb {
        json!("{\"tier\": 1}")
    } else {
        json!({ "tier": 1 })
    };
    assert_eq!(
        v["rows"][0],
        json!([
            "north",
            301,
            0.025,
            "12.50",
            false,
            "2026-07-01 9:30:00.0",
            "2026-07-01T09:30:00Z",
            meta
        ])
    );
    assert_eq!(v["rows"].as_array().map(Vec::len), Some(2));

    // Row cap, then byte cap.
    let (_, v) = e.call("POST", &path(&res, "all_rows"), &[], json!({})).await;
    assert_eq!(
        (v["rows"].as_array().map(Vec::len), &v["truncated"]),
        (Some(2), &json!(true))
    );

    // The reader cannot reach base tables; a login that can write is still held by READ ONLY
    // (error 1792) when a function it calls writes.
    let (s, v) = e.call("POST", &path(&res, "base_table"), &[], json!({})).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("upstream_failed"))
    );
    let count = || sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mw_facts.notes").fetch_one(&db);
    let before = count().await.unwrap();
    let (s, v) = e
        .call(
            "POST",
            &path(&own, "write_note"),
            &[],
            json!({ "params": { "note": "x" } }),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("upstream_failed")),
        "{v}"
    );
    assert_eq!(count().await.unwrap(), before, "READ ONLY refused the write");

    // DDL commits through START TRANSACTION READ ONLY (checked on MySQL 8.4 and MariaDB 11), so
    // a statement that is not a query, or that writes, is refused at save, even for a login with
    // DDL rights.
    for ddl in [
        "DROP TABLE notes",
        "CREATE TABLE notes_copy (a INT)",
        "SET time_zone = '+05:00'",
        // Writes are refused at save too, a `WITH ... DELETE` included.
        "WITH x AS (SELECT 'x' AS note) DELETE FROM notes WHERE note IN (SELECT note FROM x)",
    ] {
        let mut c = cfg(&owner, 1 << 20);
        c["operations"] = json!([{ "name": "ddl", "sql": ddl }]);
        let (s, v) = e
            .call(
                "POST",
                &format!("/api/v1/admin/resources/{own}/revisions"),
                &[],
                json!({ "config": c }),
            )
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{ddl}: {v}");
        let body = json!({ "operation": "ddl", "config": c });
        let (s, _) = e
            .call(
                "POST",
                &format!("/api/v1/admin/resources/{own}/dry-run"),
                &[],
                body,
            )
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{ddl}");
    }
    assert_eq!(count().await.unwrap(), before, "notes still exists");

    // Timeout: the server stops the statement; nothing keeps running.
    let started = Instant::now();
    let (s, v) = e.call("POST", &path(&own, "slow"), &[], json!({})).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    assert_eq!(v["error"]["message"], "The query exceeded its time limit.");
    assert!(started.elapsed() < Duration::from_secs(3));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let running: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE COMMAND = 'Query' AND INFO LIKE '%big a, big b%' AND ID <> CONNECTION_ID()",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(running, 0);

    // Byte cap, through a revision.
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{res}/revisions"),
            &[],
            json!({ "config": cfg(&reader, 40) }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (_, v) = e
        .call(
            "POST",
            &path(&res, "by_region"),
            &[],
            json!({ "params": { "region": "north" } }),
        )
        .await;
    assert_eq!(
        (v["rows"].as_array().map(Vec::len), &v["truncated"]),
        (Some(1), &json!(true)),
        "{v}"
    );

    // Schema: only the view the reader was granted, with column types.
    let (s, v) = e
        .call(
            "GET",
            &format!("/api/v1/admin/resources/{res}/schema"),
            &[],
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["engine"], "mysql");
    assert_eq!(v["tables"].as_array().map(Vec::len), Some(1), "{v}");
    assert_eq!(v["tables"][0]["name"], "v_metrics");
    assert_eq!(v["tables"][0]["kind"], "view");
    assert_eq!(
        v["tables"][0]["columns"][0],
        json!({ "name": "region", "type": "varchar(32)", "nullable": false })
    );

    // Dry run with `?` placeholders on a proposed config.
    let body =
        json!({ "operation": "by_region", "params": { "region": "coast" }, "config": cfg(&reader, 1 << 20) });
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{res}/dry-run"),
            &[],
            body,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["engine"].as_str(), &v["rows"]),
        (Some("mysql"), &json!([["coast", "2026-07-01", 22100]]))
    );

    // A `$n` statement on MySQL is refused at save: placeholders follow the engine.
    let mut wrong = cfg(&reader, 1 << 20);
    wrong["operations"] = json!([{ "name": "q", "sql": "SELECT 1 FROM v_metrics WHERE region = $1",
                                   "params": [{ "name": "r", "type": "text", "max_len": 8 }] }]);
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{res}/revisions"),
            &[],
            json!({ "config": wrong }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}
