#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! AC04 (named SQL) and AC05 (corpus and document scope, embedding compatibility).

mod common;

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use common::{env, key, unique, until};
use serde_json::{Value, json};

fn sql_config(reader: &str, max_bytes: u64, timeout_ms: u64) -> Value {
    json!({
        "database_url": reader,
        "schema": "facts",
        "max_bytes": max_bytes,
        "timeout_ms": timeout_ms,
        "operations": [
            { "name": "by_region", "sql": "SELECT region, month, visits, conversion_rate, is_forecast FROM v_region_metrics WHERE region = $1 ORDER BY month",
              "params": [{ "name": "region", "type": "text", "required": true, "max_len": 64 }] },
            { "name": "all_metrics", "sql": "SELECT region, name, month, visits FROM v_region_metrics ORDER BY region, month", "max_rows": 4 },
            { "name": "write_note", "sql": "SELECT lo_create(0)::text AS note" },
            { "name": "base_table", "sql": "SELECT note FROM facts.internal_notes" },
            { "name": "control_table", "sql": "SELECT count(*)::int AS n FROM public.principals" },
            { "name": "sleepy", "sql": "SELECT pg_sleep(5)::text AS slept" }
        ]
    })
}

#[tokio::test]
async fn ac04_sql_params_are_bound_writes_refused_results_capped_and_timeout_cancels() {
    let e = env(|_| {}).await;
    let res = unique("sql");
    let reader = e.secret("sql-reader", Some("mw_sql_reader"));
    e.create_resource(&res, "sql", sql_config(&reader, 1 << 20, 300))
        .await;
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
    assert_eq!(v["rows"].as_array().map(Vec::len), Some(3));
    assert_eq!(v["rows"][0], json!(["north", "2026-07-01", 12040, 0.025, false]));

    // Injection text is a bound value: no rows, no change to the statement.
    let evil = "north' OR '1'='1";
    let (s, v) = e
        .call(
            "POST",
            &path("by_region"),
            &[],
            json!({ "params": { "region": evil } }),
        )
        .await;
    assert_eq!(
        (s, v["rows"].as_array().map(Vec::len)),
        (StatusCode::OK, Some(0)),
        "{v}"
    );
    let (s, _) = e
        .call(
            "POST",
            &path("by_region"),
            &[],
            json!({ "params": { "region": "x", "sql": "DROP" } }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // Writes and reads outside the approved views fail under the read-only role.
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM facts.internal_notes")
        .fetch_one(e.db())
        .await
        .unwrap();
    for (op, body) in [
        ("write_note", json!({})),
        ("base_table", json!({})),
        ("control_table", json!({})),
    ] {
        let (s, v) = e.call("POST", &path(op), &[], body).await;
        assert_eq!(s, StatusCode::BAD_GATEWAY, "{op}: {v}");
        assert_eq!(v["error"]["code"], "upstream_failed");
    }
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM facts.internal_notes")
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!(before, after);

    // `lo_create` writes but passes the statement rules (a writable CTE does not), so a login
    // that may write is held back by the READ ONLY transaction alone. The superuser URL with another application_name is not the
    // control URL by value, so the resource saves.
    let objects = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pg_largeobject_metadata")
            .fetch_one(e.db())
            .await
            .unwrap()
    };
    let objects_before = objects().await;
    let mut writer_url = e.base_url.clone();
    writer_url.set_query(Some("application_name=mw-test-writer"));
    let writer = e.secret_value("sql-writer", writer_url.as_str());
    let rw = unique("sqlw");
    e.create_resource(&rw, "sql", sql_config(&writer, 1 << 20, 300))
        .await;
    e.grant(&rw, "sql.query").await;
    let (s, v) = e
        .call(
            "POST",
            &format!("/_mw/api/v1/sql/{rw}/write_note"),
            &[],
            json!({}),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    assert_eq!(objects().await, objects_before, "READ ONLY refused lo_create");
    // A writable CTE is refused at save, before any run.
    let mut cte = sql_config(&writer, 1 << 20, 300);
    cte["operations"] = json!([{ "name": "cte",
        "sql": "WITH w AS (INSERT INTO facts.internal_notes (note) VALUES ('x') RETURNING note) SELECT note FROM w" }]);
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{rw}/revisions"),
            &[],
            json!({ "config": cte }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM facts.internal_notes")
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!(before, after, "READ ONLY refused the write");

    // Row cap.
    let (_, v) = e.call("POST", &path("all_metrics"), &[], json!({})).await;
    assert_eq!(
        (v["rows"].as_array().map(Vec::len), &v["truncated"]),
        (Some(4), &json!(true)),
        "{v}"
    );

    // Timeout: the statement is cancelled server-side, not left running.
    let started = Instant::now();
    let (s, v) = e.call("POST", &path("sleepy"), &[], json!({})).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    assert!(started.elapsed() < Duration::from_secs(3));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let running: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE usename = 'mw_sql_reader' AND state = 'active' AND query LIKE '%pg_sleep%'",
    )
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(running, 0);

    // Byte cap, through a new revision (which also retires the old pool).
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{res}/revisions"),
            &[],
            json!({ "config": sql_config(&reader, 120, 300) }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["config"]["database_url"]["set"], true);
    assert!(
        !v.to_string().contains(super_secret_marker()),
        "resolved secret leaked"
    );
    let (_, v) = e.call("POST", &path("all_metrics"), &[], json!({})).await;
    let rows = v["rows"].as_array().map(Vec::len).unwrap_or(99);
    assert!(rows < 4 && v["truncated"] == json!(true), "{v}");
}

/// A query dropped mid-run (the client gone) closes its request row and cancels the statement.
#[tokio::test]
async fn a_dropped_sql_call_closes_its_row_and_cancels_the_statement() {
    let e = env(|_| {}).await;
    let res = unique("sqldrop");
    let reader = e.secret("sql-reader", Some("mw_sql_reader"));
    e.create_resource(&res, "sql", sql_config(&reader, 1 << 20, 5_000))
        .await;
    e.grant(&res, "sql.query").await;
    let sleeping = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity WHERE usename = 'mw_sql_reader' AND state = 'active' AND query LIKE '%pg_sleep%'",
        )
        .fetch_one(e.db())
        .await
        .unwrap()
    };
    let req = e.request(
        "POST",
        &format!("/_mw/api/v1/sql/{res}/sleepy"),
        false,
        &[],
        json!({}),
    );
    let outcome = e
        .outcome_after_drop(req, &res, until(|| async { sleeping().await > 0 }))
        .await;
    assert_eq!(outcome, "client_disconnect");
    // `until` gives up after 3 s, before the 5 s sleep ends on its own: only the cancel passes.
    until(|| async { sleeping().await == 0 }).await;
}

/// A session advisory lock taken through SQL text (`query_to_xml`) survives the rollback; the run
/// releases it before the connection goes back to the pool.
#[tokio::test]
async fn sql_run_releases_session_advisory_locks() {
    let e = env(|_| {}).await;
    let res = unique("sqllock");
    let reader = e.secret("sql-reader", Some("mw_sql_reader"));
    let config = json!({
        "database_url": reader,
        "schema": "facts",
        "operations": [{ "name": "lock", "sql": "SELECT query_to_xml('select pg_advisory_lock(424242)', true, true, '')::text AS x" }]
    });
    e.create_resource(&res, "sql", config).await;
    e.grant(&res, "sql.query").await;
    let (s, v) = e
        .call("POST", &format!("/_mw/api/v1/sql/{res}/lock"), &[], json!({}))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
          WHERE l.locktype = 'advisory' AND l.classid = 0 AND l.objid = 424242 AND a.usename = 'mw_sql_reader'",
    )
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(held, 0, "advisory lock outlived the run");
}

/// The reader password: must never appear in an API response.
fn super_secret_marker() -> &'static str {
    "mw_test_reader"
}

fn corpus_file(dir: &std::path::Path, corpus: &str, model_res: &str) -> std::path::PathBuf {
    let header = json!({ "corpus": corpus, "title": "Field handbook", "embedding_resource": model_res });
    let docs = [
        json!({ "id": "public-guide", "title": "Public guide", "source_ref": "handbook/public", "visibility": "corpus",
                "chunks": [{ "text": "Trail maps and visitor hours for the northern plains." }] }),
        json!({ "id": "salary-bands", "title": "Salary bands", "source_ref": "handbook/salaries", "visibility": "restricted",
                "chunks": [{ "text": "Confidential salary bands for field staff." }] }),
    ];
    let mut text = header.to_string();
    for d in docs {
        text.push('\n');
        text.push_str(&d.to_string());
    }
    let path = dir.join(format!("{corpus}.jsonl"));
    std::fs::write(&path, text).unwrap();
    path
}

#[tokio::test]
async fn ac05_corpus_and_document_scope_filter_before_ranking_and_mismatch_fails() {
    let e = env(|_| {}).await;
    let (model, vec_res, corpus) = (unique("emb"), unique("vec"), unique("c-"));
    e.create_resource(&model, "model", e.model_config(16)).await;
    let reader = e.secret("vec-reader", Some("mw_vector_reader"));
    e.create_resource(
        &vec_res,
        "vector",
        json!({ "database_url": reader, "schema": "vec" }),
    )
    .await;
    e.grant(&vec_res, "vector.search").await;
    e.budget(1_000_000, None, 10).await;
    let writer = kernel::secret::SecretRef::try_from(e.secret("writer", None)).unwrap();
    let spec = corpus_file(&e.dir, &corpus, &model);
    let summary = resources::load_corpus(&e.kernel, &vec_res, &spec, &writer)
        .await
        .unwrap();
    assert!(summary.contains("2 documents"), "{summary}");

    let path = format!("/_mw/api/v1/vector/{vec_res}/search");
    let search = |q: &str| json!({ "corpus": corpus, "query": q, "k": 5 });
    let ids = |v: &Value| -> Vec<String> {
        v["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["document_id"].as_str().unwrap().to_owned())
            .collect()
    };

    // Operation grants alone are not corpus grants.
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            search("salary bands"),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    sqlx::query("INSERT INTO app_corpus_grants (app_id, resource_id, corpus) VALUES ($1, $2, $3)")
        .bind(&e.app)
        .bind(&vec_res)
        .bind(&corpus)
        .execute(e.db())
        .await
        .unwrap();
    let (s, _) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            search("salary bands"),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    sqlx::query("INSERT INTO user_corpus_grants (principal_id, resource_id, corpus) VALUES ($1, $2, $3)")
        .bind(e.user)
        .bind(&vec_res)
        .bind(&corpus)
        .execute(e.db())
        .await
        .unwrap();

    // The query embedding is billed on the embedding resource, so it needs model.embed grants.
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            search("trail maps"),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    e.grant(&model, "model.embed").await;

    // The restricted document matches the query best but never appears without its grant.
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            search("Confidential salary bands for field staff"),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(ids(&v), vec!["public-guide"]);
    assert_eq!(v["usage"]["state"], "settled");
    assert!(!v.to_string().contains("Confidential"));

    sqlx::query("INSERT INTO document_grants (principal_id, resource_id, corpus, document_id) VALUES ($1, $2, $3, 'salary-bands')")
        .bind(e.user).bind(&vec_res).bind(&corpus).execute(e.db()).await.unwrap();
    let (_, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            search("Confidential salary bands for field staff"),
        )
        .await;
    assert_eq!(ids(&v).first().map(String::as_str), Some("salary-bands"), "{v}");

    // The same corpus through search.query: the same documents in the same order, the contract's
    // shape, and document_id as its only filter field.
    let legacy = ids(&v);
    // Migration 2005 backfills `search.query` from every `vector.search` grant and adds it to
    // pgvector revisions stored before it: store this revision as an old one did, replay the
    // migration's backfill statements (idempotent), and the existing grants and revision serve
    // the new route. Only the INSERT and UPDATE statements run: replaying 2005's constraint
    // changes would reset the connection protocol check to 2005's list and drop the protocols
    // later migrations (2006) add, in the test database every suite shares.
    sqlx::query("UPDATE resource_revisions SET capabilities = ARRAY['vector.search'] WHERE resource_id = $1")
        .bind(&vec_res)
        .execute(e.db())
        .await
        .unwrap();
    let backfill = backfill_statements(include_str!("../../../migrations/2005_search_query.sql"));
    assert_eq!(backfill.len(), 3, "two grant backfills and the revision update");
    for stmt in backfill {
        sqlx::raw_sql(sqlx::AssertSqlSafe(stmt))
            .execute(e.db())
            .await
            .unwrap();
    }
    let query = format!("/_mw/api/v1/search/{vec_res}/query");
    let (s, q) = e
        .call(
            "POST",
            &query,
            &[("idempotency-key", &key())],
            search("Confidential salary bands for field staff"),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{q}");
    let found: Vec<String> = q["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["source"]["document_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(found, legacy);
    assert_eq!(
        (
            q["trace"]["adapter"].as_str(),
            q["results"][0]["source"]["uri"].as_str()
        ),
        (Some("pgvector"), Some("handbook/salaries"))
    );
    let mut narrowed = search("Confidential salary bands for field staff");
    narrowed["filter"] = json!([{ "field": "document_id", "op": "in", "value": ["public-guide"] }]);
    let (_, q) = e
        .call("POST", &query, &[("idempotency-key", &key())], narrowed)
        .await;
    assert_eq!(q["results"].as_array().map(Vec::len), Some(1), "{q}");
    let mut refused = search("trail maps");
    refused["filter"] = json!([{ "field": "document_id", "op": "gt", "value": "a" }]);
    let (s, q) = e
        .call("POST", &query, &[("idempotency-key", &key())], refused)
        .await;
    assert_eq!(
        (s, q["error"]["field"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("/filter/0/op"))
    );

    // Embedding dimension no longer matches the corpus: explicit refusal, nothing dispatched.
    let dispatched = e.rec.total();
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{model}/revisions"),
            &[],
            json!({ "config": e.model_config(8) }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            search("trail maps"),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("unsupported_capability"))
    );
    assert_eq!(e.rec.total(), dispatched);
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

/// The data statements of a migration (`INSERT` and `UPDATE`), without its comments and schema
/// changes, so a test replays the backfill alone.
fn backfill_statements(sql: &str) -> Vec<String> {
    let code: String = sql
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    code.split(';')
        .map(str::trim)
        .filter(|s| s.starts_with("INSERT") || s.starts_with("UPDATE"))
        .map(str::to_owned)
        .collect()
}
