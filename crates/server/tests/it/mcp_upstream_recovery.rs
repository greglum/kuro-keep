//! Recovery revocation SQL (`deploy/host/revocations-{read,apply}.sql`) for upstream MCP servers:
//! an upstream turned off or denied private networks on live, a tool approval live no longer
//! holds, and per-tool grants live removed all stay off after a restore. A backup from before
//! migration 2024 (or 2023) still reconciles, and so does a live database left there. Every
//! restore also forgets the upstreams' revision hints (`deploy/host/recovery-copy.sh`, step 4).

use sqlx::{PgPool, migrate::Migrator, postgres::PgPoolOptions, types::Uuid};

const READ_SQL: &str = include_str!("../../../../deploy/host/revocations-read.sql");
const APPLY_SQL: &str = include_str!("../../../../deploy/host/revocations-apply.sql");
const RESTORE_SH: &str = include_str!("../../../../deploy/host/recovery-copy.sh");

/// Run the restore's step-4 block that forgets revision hints, exactly as the script ships it.
async fn forget_hints(db: &PgPool) {
    let start = RESTORE_SH.find("DO $hints$").expect("hint block");
    let end = RESTORE_SH[start..].find("END $hints$;").expect("hint block end") + start;
    exec(db, &RESTORE_SH[start..end + "END $hints$;".len()]).await;
}

async fn database(suffix: &str, below: Option<i64>) -> PgPool {
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_mcp_upstream_recovery".into());
    let name = format!("mw_mcprec_{suffix}_{}", Uuid::new_v4().simple());
    let url = kernel::test_db::create_isolated_database(&base, &name).await;
    let db = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect");
    let migrations = kernel::MIGRATOR
        .migrations
        .iter()
        .filter(|m| below.is_none_or(|v| m.version < v))
        .cloned()
        .collect();
    Migrator::with_migrations(migrations)
        .run(&db)
        .await
        .expect("migrations");
    db
}

async fn exec(db: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(db)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Load the live rows into the copy and apply; a second run must change nothing.
async fn apply(db: &PgPool, live: &[String]) -> String {
    let mut conn = db.acquire().await.expect("conn");
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS pg_temp.live; CREATE TEMP TABLE live (t text NOT NULL, k text NOT NULL)",
    )
    .execute(&mut *conn)
    .await
    .expect("temp live");
    for stmt in live {
        sqlx::query(sqlx::AssertSqlSafe(stmt.as_str()))
            .execute(&mut *conn)
            .await
            .expect("insert live");
    }
    // Define the function only, so the first run's summary can be read.
    let define = APPLY_SQL.replace("SELECT pg_temp.apply_revocations();", "");
    sqlx::raw_sql(sqlx::AssertSqlSafe(define))
        .execute(&mut *conn)
        .await
        .expect("revocations-apply.sql");
    let summary: String = sqlx::query_scalar("SELECT pg_temp.apply_revocations()")
        .fetch_one(&mut *conn)
        .await
        .expect("apply");
    let again: String = sqlx::query_scalar("SELECT pg_temp.apply_revocations()")
        .fetch_one(&mut *conn)
        .await
        .expect("apply again");
    assert!(
        again.contains("revocations applied: 0 grant(s) removed"),
        "{again}"
    );
    assert!(
        again.ends_with(
            "0 MCP upstream(s) turned off or kept off private networks, 0 MCP tool approval(s) revoked"
        ),
        "{again}"
    );
    summary
}

/// One principal, app and group.
const PEOPLE: &str = "
    INSERT INTO principals (id, issuer, subject, is_operator) VALUES ('PID', 'http://localhost:9090', 'sub-rec', false);
    INSERT INTO apps (id, display_name, enabled) VALUES ('rec-app', 'rec-app', true);
    INSERT INTO groups (id, display_name) VALUES ('rec-group', 'rec-group');
";

/// Upstream `up-a` with tools `t1` and `t2`, both approved and granted to all three.
const SEED: &str = "
    INSERT INTO mcp_upstreams (id, display_name, endpoint_url, allow_private_network, enabled, created_by)
         VALUES ('up-a', 'A', 'http://10.0.0.5/mcp', true, true, 'PID');
    INSERT INTO mcp_upstream_tools (upstream_id, tool_name, input_schema, definition_sha256, approved, approved_sha256)
         VALUES ('up-a', 't1', '{}', 'h1', true, 'h1'), ('up-a', 't2', '{}', 'h2', true, 'h2');
    INSERT INTO app_mcp_tool_grants (app_id, upstream_id, tool_name, granted_by)
         SELECT 'rec-app', 'up-a', t, 'PID' FROM unnest(ARRAY['t1', 't2']) t;
    INSERT INTO user_mcp_tool_grants (principal_id, upstream_id, tool_name, granted_by)
         SELECT 'PID', 'up-a', t, 'PID' FROM unnest(ARRAY['t1', 't2']) t;
    INSERT INTO group_mcp_tool_grants (group_id, upstream_id, tool_name, granted_by)
         SELECT 'rec-group', 'up-a', t, 'PID' FROM unnest(ARRAY['t1', 't2']) t;
";

#[tokio::test]
async fn mcp_upstream_revocations_made_on_live_survive_a_restore() {
    let db = database("current", None).await;
    let pid = Uuid::new_v4().to_string();
    exec(&db, &PEOPLE.replace("PID", &pid)).await;
    exec(&db, &SEED.replace("PID", &pid)).await;
    // Live, after the backup: the upstream is off and public only, t2 lost its approval, and t1
    // keeps only its app grant.
    exec(
        &db,
        "UPDATE mcp_upstreams SET enabled = false, allow_private_network = false;
         UPDATE mcp_upstream_tools SET approved = false WHERE tool_name = 't2';
         DELETE FROM user_mcp_tool_grants; DELETE FROM group_mcp_tool_grants;
         DELETE FROM app_mcp_tool_grants WHERE tool_name = 't2';",
    )
    .await;
    let live: Vec<String> = sqlx::query_scalar(READ_SQL)
        .fetch_all(&db)
        .await
        .expect("revocations-read.sql");
    // The restored copy is the backup: everything back on.
    exec(&db, "TRUNCATE mcp_upstreams CASCADE").await;
    exec(&db, &SEED.replace("PID", &pid)).await;

    exec(
        &db,
        "UPDATE mcp_upstreams SET negotiated_protocol_version = '2026-07-28'",
    )
    .await;
    let fence: String = sqlx::query_scalar("SELECT updated_at::text FROM mcp_upstreams WHERE id = 'up-a'")
        .fetch_one(&db)
        .await
        .expect("fence");

    let summary = apply(&db, &live).await;
    assert!(summary.contains("1 MCP upstream(s) turned off"), "{summary}");
    assert!(summary.contains("1 MCP tool approval(s) revoked"), "{summary}");
    forget_hints(&db).await;
    let (hint, after): (Option<String>, String) = sqlx::query_as(
        "SELECT negotiated_protocol_version, updated_at::text FROM mcp_upstreams WHERE id = 'up-a'",
    )
    .fetch_one(&db)
    .await
    .expect("hint");
    assert_eq!(
        (hint, after),
        (None, fence),
        "a restore forgets the hint and keeps the fence"
    );
    let state: (bool, bool, Vec<String>, i64) = sqlx::query_as(
        "SELECT u.enabled, u.allow_private_network,
                (SELECT array_agg(tool_name ORDER BY tool_name) FROM mcp_upstream_tools WHERE approved),
                (SELECT count(*) FROM app_mcp_tool_grants) * 100 + (SELECT count(*) FROM user_mcp_tool_grants) * 10
                  + (SELECT count(*) FROM group_mcp_tool_grants)
           FROM mcp_upstreams u WHERE u.id = 'up-a'",
    )
    .fetch_one(&db)
    .await
    .expect("state");
    assert_eq!(state, (false, false, vec!["t1".to_owned()], 100));

    // A drifted approval on live (approved for another hash) does not carry over either.
    exec(
        &db,
        "UPDATE mcp_upstream_tools SET definition_sha256 = 'h1b' WHERE tool_name = 't1'",
    )
    .await;
    let live: Vec<String> = sqlx::query_scalar(READ_SQL).fetch_all(&db).await.expect("read");
    exec(
        &db,
        "UPDATE mcp_upstream_tools SET definition_sha256 = 'h1' WHERE tool_name = 't1'",
    )
    .await;
    let summary = apply(&db, &live).await;
    assert!(summary.contains("1 MCP tool approval(s) revoked"), "{summary}");

    // A registration that moved to another endpoint has its own approvals, even for equal hashes.
    exec(
        &db,
        "UPDATE mcp_upstreams SET endpoint_url = 'https://replacement.example/mcp',
                                  enabled = true, allow_private_network = true;
         UPDATE mcp_upstream_tools SET approved = true",
    )
    .await;
    let live: Vec<String> = sqlx::query_scalar(READ_SQL).fetch_all(&db).await.expect("read");
    exec(&db, "TRUNCATE mcp_upstreams CASCADE").await;
    exec(&db, &SEED.replace("PID", &pid)).await;
    let summary = apply(&db, &live).await;
    assert!(summary.contains("1 MCP upstream(s) turned off"), "{summary}");
    assert!(summary.contains("2 MCP tool approval(s) revoked"), "{summary}");
    let state: (bool, bool) =
        sqlx::query_as("SELECT enabled, allow_private_network FROM mcp_upstreams WHERE id = 'up-a'")
            .fetch_one(&db)
            .await
            .expect("restored upstream state");
    assert_eq!(state, (false, false));
}

#[tokio::test]
async fn mcp_upstream_revocations_apply_to_backups_from_before_2024_and_2023() {
    let live = database("live", None).await;
    let pid = Uuid::new_v4().to_string();
    exec(&live, &PEOPLE.replace("PID", &pid)).await;
    exec(&live, &SEED.replace("PID", &pid)).await;
    exec(&live, "UPDATE mcp_upstreams SET allow_private_network = false").await;
    let rows: Vec<String> = sqlx::query_scalar(READ_SQL)
        .fetch_all(&live)
        .await
        .expect("revocations-read.sql");
    for (suffix, below) in [("pre2024", 2024), ("pre2023", 2023)] {
        let copy = database(suffix, Some(below)).await;
        let principal = format!(
            "INSERT INTO principals (id, issuer, subject, is_operator) VALUES ('{pid}', 'http://localhost:9090', 'sub-rec', false)"
        );
        exec(&copy, &principal).await;
        if below == 2024 {
            exec(
                &copy,
                &format!(
                    "INSERT INTO mcp_upstreams (id, display_name, endpoint_url, allow_private_network, created_by)
                     VALUES ('up-a', 'A', 'http://10.0.0.5/mcp', true, '{pid}')"
                ),
            )
            .await;
        }
        let summary = apply(&copy, &rows).await;
        // A copy from before the hint column (or table) restores without one.
        forget_hints(&copy).await;
        let off = if below == 2024 { "1" } else { "0" };
        assert!(
            summary.contains(&format!("{off} MCP upstream(s) turned off")),
            "{suffix}: {summary}"
        );
    }
}

#[tokio::test]
async fn mcp_upstream_revocations_read_a_live_database_left_before_2024_or_2023() {
    for (suffix, below) in [("live2023", 2024), ("live2022", 2023)] {
        let live = database(suffix, Some(below)).await;
        let pid = Uuid::new_v4().to_string();
        let principal = format!(
            "INSERT INTO principals (id, issuer, subject, is_operator) VALUES ('{pid}', 'http://localhost:9090', 'sub-rec', false)"
        );
        exec(&live, &principal).await;
        if below == 2024 {
            let upstream = format!(
                "INSERT INTO mcp_upstreams (id, display_name, endpoint_url, allow_private_network, created_by)
                 VALUES ('up-a', 'A', 'http://10.0.0.5/mcp', true, '{pid}')"
            );
            exec(&live, &upstream).await;
        }
        let rows: Vec<String> = sqlx::query_scalar(READ_SQL)
            .fetch_all(&live)
            .await
            .unwrap_or_else(|e| panic!("revocations-read.sql below {below}: {e}"));
        assert!(
            rows.iter()
                .all(|r| r.starts_with("INSERT INTO pg_temp.live VALUES (") && r.ends_with(");")),
            "{rows:?}"
        );
        let mcp: Vec<&str> = rows
            .iter()
            .map(String::as_str)
            .filter(|r| r.contains("mcp_"))
            .collect();
        if below == 2024 {
            assert_eq!(mcp.len(), 2, "{mcp:?}");
            assert!(mcp.contains(&"INSERT INTO pg_temp.live VALUES ('mcp_upstreams.private', 'up-a');"));
            assert!(mcp.iter().any(|row| row.contains("'mcp_upstreams.endpoint'")));
        } else {
            assert!(mcp.is_empty(), "{mcp:?}");
        }

        // The restored copy is current, with the upstream on and its tools approved and granted:
        // live has none of that, so none of it stays.
        let copy = database(&format!("{suffix}_copy"), None).await;
        exec(&copy, &PEOPLE.replace("PID", &pid)).await;
        exec(&copy, &SEED.replace("PID", &pid)).await;
        let summary = apply(&copy, &rows).await;
        assert!(summary.contains("1 MCP upstream(s) turned off"), "{summary}");
        assert!(summary.contains("2 MCP tool approval(s) revoked"), "{summary}");
        let state: (bool, bool, i64) = sqlx::query_as(
            "SELECT u.enabled, u.allow_private_network,
                    (SELECT count(*) FROM mcp_upstream_tools WHERE approved)
                      + (SELECT count(*) FROM app_mcp_tool_grants) + (SELECT count(*) FROM user_mcp_tool_grants)
                      + (SELECT count(*) FROM group_mcp_tool_grants)
               FROM mcp_upstreams u WHERE u.id = 'up-a'",
        )
        .fetch_one(&copy)
        .await
        .expect("state");
        assert_eq!(state, (false, below == 2024, 0), "{suffix}");
    }
}

/// Text read through the XML path comes back exactly, quotes, markup and all.
#[tokio::test]
async fn mcp_upstream_revocations_read_keeps_names_exactly() {
    let db = database("names", None).await;
    let pid = Uuid::new_v4().to_string();
    exec(&db, &PEOPLE.replace("PID", &pid)).await;
    exec(&db, &SEED.replace("PID", &pid)).await;
    let name = "a'b&<c>\"é]]>";
    sqlx::query(
        "INSERT INTO mcp_upstream_tools (upstream_id, tool_name, input_schema, definition_sha256, approved, approved_sha256)
         VALUES ('up-a', $1, '{}', 'h3', true, 'h3')",
    )
    .bind(name)
    .execute(&db)
    .await
    .expect("odd tool");
    let want: String = sqlx::query_scalar(
        "SELECT format('INSERT INTO pg_temp.live VALUES (%L, %L);', 'mcp_upstream_tools.approved',
                       jsonb_build_object('u', 'up-a', 't', $1::text, 'h', 'h3')::text)",
    )
    .bind(name)
    .fetch_one(&db)
    .await
    .expect("want");
    let rows: Vec<String> = sqlx::query_scalar(READ_SQL).fetch_all(&db).await.expect("read");
    assert!(rows.contains(&want), "{want} not in {rows:?}");
}
