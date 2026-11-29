#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Operator SQL tools on PostgreSQL: schema browsing, dry runs (current and proposed config),
//! their audit (names, never values), the engine default, the database host check and the
//! refusal of the deployment's own secrets as a resource database URL, and the SQL Server flag.

mod common;

use axum::http::StatusCode;
use common::{env, env_config, unique};
use serde_json::{Value, json};

fn config(reader: &str) -> Value {
    json!({
        "database_url": reader,
        "schema": "facts",
        "operations": [
            { "name": "by_region", "sql": "SELECT region, month, visits FROM v_region_metrics WHERE region = $1 ORDER BY month",
              "params": [{ "name": "region", "type": "text", "required": true, "max_len": 64 }] },
            { "name": "all_metrics", "sql": "SELECT region, month FROM v_region_metrics ORDER BY region, month" },
            { "name": "write_note", "sql": "SELECT lo_create(0)::text AS note" }
        ]
    })
}

#[tokio::test]
async fn schema_browse_and_dry_run_are_operator_tools_audited_without_values() {
    let e = env(|_| {}).await;
    let res = unique("sqla");
    let reader = e.secret("sql-reader", Some("mw_sql_reader"));
    e.create_resource(&res, "sql", config(&reader)).await;
    let base = format!("/api/v1/admin/resources/{res}");

    // Stored revisions without `engine` are PostgreSQL; new ones say so.
    // Ids are random and the suite shares one database, so page until the resource appears.
    let mut cursor = String::new();
    let item = loop {
        let (_, v) = e
            .call(
                "GET",
                &format!("/api/v1/admin/resources?limit=200{cursor}"),
                &[],
                Value::Null,
            )
            .await;
        if let Some(i) = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == res.as_str())
        {
            break i.clone();
        }
        cursor = format!("&cursor={}", v["next_cursor"].as_str().expect("resource listed"));
    };
    assert_eq!(item["config"]["engine"], "postgres");

    // Schema: only what the reader may see (the views, not the base tables).
    let (s, v) = e.call("GET", &format!("{base}/schema"), &[], Value::Null).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["engine"].as_str(), v["schema"].as_str()),
        (Some("postgres"), Some("facts"))
    );
    let names: Vec<&str> = v["tables"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(names, ["v_region_metrics", "v_regions"], "{v}");
    assert_eq!(v["tables"][0]["kind"], "view");
    assert_eq!(
        v["tables"][0]["columns"][0],
        json!({ "name": "region", "type": "text", "nullable": true })
    );
    assert_eq!((&v["truncated"], &v["warnings"]), (&json!(false), &json!([])));

    // Dry run of the current revision: first rows, columns, time, the revision used.
    let marker = "north";
    let body = json!({ "operation": "by_region", "params": { "region": marker } });
    let (s, v) = e.call("POST", &format!("{base}/dry-run"), &[], body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["columns"], json!(["region", "month", "visits"]));
    assert_eq!(v["rows"][0], json!(["north", "2026-07-01", 12040]));
    assert_eq!((&v["revision"], &v["truncated"]), (&json!(1), &json!(false)));
    assert!(v["elapsed_ms"].is_u64());

    // Capped at 20 rows whatever the operation allows; nine rows fit.
    let (_, v) = e
        .call(
            "POST",
            &format!("{base}/dry-run"),
            &[],
            json!({ "operation": "all_metrics" }),
        )
        .await;
    assert_eq!(v["rows"].as_array().map(Vec::len), Some(9), "{v}");

    // A proposed config runs on its own pool and leaves the revision alone.
    let mut proposed = config(&reader);
    proposed["operations"][1]["sql"] = json!("SELECT region FROM v_regions ORDER BY region");
    let body = json!({ "operation": "all_metrics", "config": proposed });
    let (s, v) = e.call("POST", &format!("{base}/dry-run"), &[], body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["rows"].as_array().map(Vec::len), &v["revision"]),
        (Some(3), &Value::Null)
    );
    let current: i32 = sqlx::query_scalar("SELECT current_revision FROM resources WHERE id = $1")
        .bind(&res)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!(current, 1);

    // Writes are refused by the read-only guard; unknown operations are refused before any run.
    let (s, v) = e
        .call(
            "POST",
            &format!("{base}/dry-run"),
            &[],
            json!({ "operation": "write_note" }),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("upstream_failed"))
    );
    let (s, _) = e
        .call(
            "POST",
            &format!("{base}/dry-run"),
            &[],
            json!({ "operation": "nope" }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // The metadata service is never a database host, for any engine.
    let imds = e.secret_value("imds-url", "postgres://reader:pw@169.254.169.254:5432/facts");
    let mut bad = config(&reader);
    bad["database_url"] = json!(imds);
    let body = json!({ "operation": "all_metrics", "config": bad });
    let (s, v) = e.call("POST", &format!("{base}/dry-run"), &[], body).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("unavailable")),
        "{v}"
    );

    let audit: Vec<(String, Value)> = sqlx::query_as(
        "SELECT outcome, detail FROM audit_events WHERE action = 'resource.dry_run' AND target_id = $1 ORDER BY id",
    )
    .bind(&res)
    .fetch_all(e.db())
    .await
    .unwrap();
    let outcomes: Vec<&str> = audit.iter().map(|(o, _)| o.as_str()).collect();
    assert_eq!(
        outcomes,
        ["success", "success", "success", "refused", "refused", "refused"]
    );
    assert_eq!(audit[0].1["params"], json!(["region"]));
    assert_eq!(audit[0].1["rows"], json!(3));
    // A proposed config's audit says what ran: engine, schema, reference (not value) and SQL.
    assert_eq!(audit[0].1.get("sql"), None);
    assert_eq!(
        (&audit[2].1["engine"], &audit[2].1["schema"]),
        (&json!("postgres"), &json!("facts"))
    );
    assert_eq!(
        (&audit[2].1["database_url"], &audit[2].1["sql"]),
        (&json!(reader), &proposed["operations"][1]["sql"])
    );
    for (_, detail) in &audit {
        assert!(
            !detail.to_string().contains(marker),
            "audit carries no values: {detail}"
        );
    }

    // Not a SQL resource.
    let model = unique("m");
    e.create_resource(&model, "model", e.model_config(8)).await;
    let (_, v) = e
        .call(
            "GET",
            &format!("/api/v1/admin/resources/{model}/schema"),
            &[],
            Value::Null,
        )
        .await;
    assert_eq!(v["error"]["code"], "unsupported_capability");
}

#[tokio::test]
async fn database_urls_never_reuse_the_control_database_or_oidc_secret() {
    const OIDC: &str = "env:MW_TEST_R3_OIDC_CLIENT_SECRET";
    const RESERVED: &str = "database_url may not be the control database URL or the OIDC client secret";
    let e = env_config(|c| c.oidc.client_secret = Some(OIDC.to_owned().try_into().unwrap())).await;
    let reader = e.secret("sql-reader", Some("mw_sql_reader"));
    let control = format!("file:{}", e.dir.join("control-url").display());
    // Same value as the control URL under another reference.
    let alias = e.secret_value("alias", e.base_url.as_str());
    for (kind, url) in [
        ("sql", control.as_str()),
        ("sql", alias.as_str()),
        ("sql", OIDC),
        ("vector", control.as_str()),
    ] {
        let mut cfg = config(&reader);
        if kind == "vector" {
            cfg = json!({ "schema": "vec" });
        }
        cfg["database_url"] = json!(url);
        let body = json!({ "id": unique("res"), "kind": kind, "display_name": "x", "config": cfg });
        let (s, v) = e.call("POST", "/api/v1/admin/resources", &[], body).await;
        assert_eq!(
            (s, v["error"]["message"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some(RESERVED)),
            "{kind} {url}"
        );
    }
    // Primary env:KUROKEEP_* and legacy env:KUROGATE_* / env:MW_* prefixes are accepted as database_url refs.
    for url in [
        "env:KUROKEEP_SQL_READER_TEST",
        "env:KUROGATE_SQL_READER_TEST",
        "env:MW_SQL_READER_TEST",
    ] {
        let cfg = config(url);
        let body = json!({ "id": unique("res"), "kind": "sql", "display_name": "x", "config": cfg });
        let (s, v) = e.call("POST", "/api/v1/admin/resources", &[], body).await;
        assert_eq!(s, StatusCode::CREATED, "{url}: {v}");
    }
    // Any other environment variable or host file is out of scope, refused before it is read.
    for url in ["env:HOME", "file:/etc/hosts"] {
        let mut cfg = config(&reader);
        cfg["database_url"] = json!(url);
        let body = json!({ "id": unique("res"), "kind": "sql", "display_name": "x", "config": cfg });
        let (s, v) = e.call("POST", "/api/v1/admin/resources", &[], body).await;
        assert_eq!(
            (s, v["error"]["message"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some(OUT_OF_SCOPE)),
            "{url}"
        );
    }

    let res = unique("sqlr");
    e.create_resource(&res, "sql", config(&reader)).await;
    let mut bad = config(&reader);
    bad["database_url"] = json!(alias);
    let body = json!({ "operation": "all_metrics", "config": bad });
    let base = format!("/api/v1/admin/resources/{res}");
    let (s, v) = e.call("POST", &format!("{base}/dry-run"), &[], body).await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some(RESERVED))
    );
    let body = json!({ "config": bad });
    let (s, _) = e.call("POST", &format!("{base}/revisions"), &[], body).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // The refused dry run's audit names the reference that was tried, never its value.
    let detail: Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE action = 'resource.dry_run' AND target_id = $1",
    )
    .bind(&res)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(
        (&detail["database_url"], &detail["code"]),
        (&json!(alias), &json!("validation_failed"))
    );
    assert!(!detail.to_string().contains(e.base_url.as_str()));

    // A proposed config the statement rules refuse is still audited with what it tried.
    let mut refused = config(&reader);
    refused["operations"][1]["sql"] = json!("SELECT region FROM v_region_metrics -- x");
    let body = json!({ "operation": "all_metrics", "config": refused });
    let (s, _) = e.call("POST", &format!("{base}/dry-run"), &[], body).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let detail: Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE action = 'resource.dry_run' AND target_id = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(&res)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(
        [
            &detail["engine"],
            &detail["schema"],
            &detail["database_url"],
            &detail["sql"]
        ],
        [
            &json!("postgres"),
            &json!("facts"),
            &json!(reader),
            &refused["operations"][1]["sql"]
        ]
    );

    // A revision stored before the rule (written directly) is refused when its pool is built.
    sqlx::query(
        "UPDATE resource_revisions SET config = jsonb_set(config, '{database_url}', to_jsonb($2::text))
          WHERE resource_id = $1",
    )
    .bind(&res)
    .bind(&control)
    .execute(e.db())
    .await
    .unwrap();
    let (s, v) = e.call("GET", &format!("{base}/schema"), &[], Value::Null).await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some(RESERVED))
    );

    // A stored reference out of scope (an existing host file) is never read: its pool is refused
    // and the listing shows it as not set.
    sqlx::query(
        "UPDATE resource_revisions SET config = jsonb_set(config, '{database_url}', '\"file:/etc/hosts\"')
          WHERE resource_id = $1",
    )
    .bind(&res)
    .execute(e.db())
    .await
    .unwrap();
    let (s, v) = e.call("GET", &format!("{base}/schema"), &[], Value::Null).await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some(OUT_OF_SCOPE))
    );
    let mut cursor = String::new();
    let item = loop {
        let url = format!("/api/v1/admin/resources?limit=200{cursor}");
        let (_, v) = e.call("GET", &url, &[], Value::Null).await;
        let items = v["items"].as_array().unwrap();
        if let Some(i) = items.iter().find(|i| i["id"] == res.as_str()) {
            break i.clone();
        }
        cursor = format!("&cursor={}", v["next_cursor"].as_str().expect("resource listed"));
    };
    assert_eq!(
        item["config"]["database_url"],
        json!({ "ref": "file:/etc/hosts", "set": false })
    );
}

const OUT_OF_SCOPE: &str = "database_url must be env:KUROKEEP_* (or legacy env:KUROGATE_* / env:MW_*) or a file inside /run/secrets or connection_secrets_dir";

/// SQL Server resources need `experimental_sqlserver`: refused on save, on a proposed dry run,
/// and when a pool is built for a stored revision.
#[tokio::test]
async fn sqlserver_needs_the_experimental_flag() {
    const FLAG: &str = "engine sqlserver is experimental (never run against a live server); it needs experimental_sqlserver in the server config";
    let e = env_config(|c| c.experimental_sqlserver = false).await;
    let reader = e.secret("sql-reader", Some("mw_sql_reader"));
    let mssql = json!({
        "engine": "sqlserver", "database_url": reader, "schema": "facts",
        "operations": [{ "name": "one", "sql": "SELECT 1 AS n" }]
    });
    let body = json!({ "id": unique("ms"), "kind": "sql", "display_name": "x", "config": mssql });
    let (s, v) = e.call("POST", "/api/v1/admin/resources", &[], body).await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some(FLAG))
    );

    let res = unique("msr");
    e.create_resource(&res, "sql", config(&reader)).await;
    let base = format!("/api/v1/admin/resources/{res}");
    let body = json!({ "operation": "one", "config": mssql });
    let (s, v) = e.call("POST", &format!("{base}/dry-run"), &[], body).await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some(FLAG))
    );

    sqlx::query("UPDATE resource_revisions SET config = $2 WHERE resource_id = $1")
        .bind(&res)
        .bind(&mssql)
        .execute(e.db())
        .await
        .unwrap();
    let (s, v) = e.call("GET", &format!("{base}/schema"), &[], Value::Null).await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some(FLAG))
    );
}

/// A vector store gets the same database address check as a SQL resource: the metadata service
/// is refused before any connection, with the fixed answer.
#[tokio::test]
async fn vector_pool_refuses_the_metadata_address() {
    let e = env(|_| {}).await;
    let res = unique("vec");
    let imds = e.secret_value("imds-url", "postgres://reader:pw@169.254.169.254:5432/vectors");
    e.create_resource(&res, "vector", json!({ "database_url": imds, "schema": "vec" }))
        .await;
    let (s, v) = e
        .call(
            "GET",
            &format!("/api/v1/admin/resources/{res}/corpora"),
            &[],
            Value::Null,
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str(), v["error"]["message"].as_str()),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("unavailable"),
            Some("The database address is not allowed.")
        ),
        "{v}"
    );
    assert!(!v.to_string().contains("169.254"), "{v}");
}
