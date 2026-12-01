//! Recovery revocation SQL (`deploy/host/revocations-{read,apply}.sql`) integration tests:
//! 1. Post-2018 live & restored DB: deleted groups, revoked group grants, OIDC-vs-manual
//!    membership source drift, and API keys revoked on live cannot be resurrected by a restore.
//! 2. Post-2018 live DB + pre-2018 restored backup (lacking group tables): recovery succeeds
//!    cleanly and removes revoked direct grants before startup migrations run.
//! 3. Conversation storage opt-outs and active guardrail locks made on live after the backup hold.

use sqlx::{migrate::Migrator, postgres::PgPoolOptions, types::Uuid};

const READ_SQL: &str = include_str!("../../../deploy/host/revocations-read.sql");
const APPLY_SQL: &str = include_str!("../../../deploy/host/revocations-apply.sql");

async fn apply_live_and_revocations(conn: &mut sqlx::PgConnection, live_inserts: &[String]) {
    sqlx::query("CREATE TEMP TABLE live (t text NOT NULL, k text NOT NULL)")
        .execute(&mut *conn)
        .await
        .expect("temp live");
    for stmt in live_inserts {
        sqlx::query(sqlx::AssertSqlSafe(stmt.as_str()))
            .execute(&mut *conn)
            .await
            .expect("insert live");
    }
    sqlx::raw_sql(APPLY_SQL)
        .execute(&mut *conn)
        .await
        .expect("revocations-apply.sql");
    // Re-invoking the temp function confirms both idempotency and the summary line format.
    let summary: String = sqlx::query_scalar("SELECT pg_temp.apply_revocations()")
        .fetch_one(&mut *conn)
        .await
        .expect("summary");
    assert!(
        summary.contains("revocations applied: 0 grant(s) removed"),
        "{summary}"
    );
}

#[tokio::test]
async fn recovery_revocation_sql_reconciles_deleted_groups_grants_and_membership_sources() {
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_revocation_recovery".into());
    let url = format!("{base}_post2018");
    kernel::test_db::create_database(&url, true).await;
    let db = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("post-2018 db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    let user_id = Uuid::new_v4();
    sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, 'http://localhost:9090', $2, false)")
        .bind(user_id)
        .bind(format!("sub-{user_id}"))
        .execute(&db)
        .await
        .expect("principal");
    let app_id = "rec-app";
    let model_id = "rec-model";
    sqlx::query("INSERT INTO apps (id, display_name, enabled) VALUES ($1, $1, true)")
        .bind(app_id)
        .execute(&db)
        .await
        .expect("app");
    sqlx::query("INSERT INTO resources (id, kind, display_name, enabled, current_revision) VALUES ($1, 'model', $1, true, 1)")
        .bind(model_id)
        .execute(&db)
        .await
        .expect("resource");

    let g_keep = "keep-group";
    let g_drop = "drop-group";
    for g in [g_keep, g_drop] {
        sqlx::query("INSERT INTO groups (id, display_name) VALUES ($1, $1)")
            .bind(g)
            .execute(&db)
            .await
            .expect("group");
    }
    // Live snapshot: g_keep has an 'oidc' membership, while g_drop will be deleted after backup.
    sqlx::query("INSERT INTO group_members (group_id, principal_id, source) VALUES ($1, $2, 'oidc')")
        .bind(g_keep)
        .bind(user_id)
        .execute(&db)
        .await
        .expect("live oidc member");

    // Two API keys: one revoked on live after the snapshot, one still active.
    let (key_revoked, key_kept) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query(
        "INSERT INTO api_keys (id, name, key_prefix, secret_hash, principal_id, app_id, revoked_at)
         VALUES ($1, 'revoked', 'kkp_revoked1', repeat('0', 64), $3, $4, now()),
                ($2, 'kept', 'kkp_kept0001', repeat('1', 64), $3, $4, NULL)",
    )
    .bind(key_revoked)
    .bind(key_kept)
    .bind(user_id)
    .bind(app_id)
    .execute(&db)
    .await
    .expect("api keys");

    let inserts: Vec<String> = sqlx::query_scalar(READ_SQL)
        .fetch_all(&db)
        .await
        .expect("revocations-read.sql");

    // The backup still has the revoked key active.
    sqlx::query("UPDATE api_keys SET revoked_at = NULL WHERE id = $1")
        .bind(key_revoked)
        .execute(&db)
        .await
        .expect("restored key");

    // Mutate DB to resemble an older restored backup: g_keep has a 'manual' membership (must NOT
    // outlive live 'oidc'), g_keep has a revoked group_app, and g_drop still has grants/members.
    sqlx::query("UPDATE group_members SET source = 'manual' WHERE group_id = $1 AND principal_id = $2")
        .bind(g_keep)
        .bind(user_id)
        .execute(&db)
        .await
        .expect("downgrade sim");
    sqlx::query("INSERT INTO group_app_access (group_id, app_id) VALUES ($1, $2)")
        .bind(g_keep)
        .bind(app_id)
        .execute(&db)
        .await
        .expect("stale group_app");
    sqlx::query("INSERT INTO group_members (group_id, principal_id, source) VALUES ($1, $2, 'manual')")
        .bind(g_drop)
        .bind(user_id)
        .execute(&db)
        .await
        .expect("stale member");
    sqlx::query("INSERT INTO group_resource_grants (group_id, resource_id, operation) VALUES ($1, $2, 'model.generate')")
        .bind(g_drop)
        .bind(model_id)
        .execute(&db)
        .await
        .expect("stale group_resource");
    sqlx::query("INSERT INTO group_corpus_grants (group_id, resource_id, corpus) VALUES ($1, $2, 'kb')")
        .bind(g_drop)
        .bind(model_id)
        .execute(&db)
        .await
        .expect("stale group_corpus");

    // Simulate g_drop deleted after the backup snapshot.
    let live_inserts: Vec<String> = inserts.into_iter().filter(|s| !s.contains(g_drop)).collect();

    let mut conn = db.acquire().await.expect("conn");
    apply_live_and_revocations(&mut conn, &live_inserts).await;

    let manual_survived: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM group_members WHERE group_id = $1 AND principal_id = $2)",
    )
    .bind(g_keep)
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await
    .expect("check manual");
    assert!(
        !manual_survived,
        "restored manual row must not outlive live oidc row"
    );

    let drop_survived: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM groups WHERE id = $1)")
        .bind(g_drop)
        .fetch_one(&mut *conn)
        .await
        .expect("check drop");
    assert!(!drop_survived, "deleted group must not survive restore");

    let stale_app_grant: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM group_app_access WHERE group_id = $1 AND app_id = $2)",
    )
    .bind(g_keep)
    .bind(app_id)
    .fetch_one(&mut *conn)
    .await
    .expect("check app grant");
    assert!(
        !stale_app_grant,
        "revoked group_app grant must not survive restore"
    );

    let revoked: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM api_keys WHERE revoked_at IS NOT NULL ORDER BY id")
            .fetch_all(&mut *conn)
            .await
            .expect("check api keys");
    assert_eq!(
        revoked,
        vec![key_revoked],
        "only the key revoked on live must be revoked after restore"
    );
}

#[tokio::test]
async fn recovery_revocation_sql_handles_pre_2018_backup_against_current_live_db() {
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_revocation_recovery".into());
    let live_url = format!("{base}_live_cur");
    let restore_url = format!("{base}_restore_pre2018");
    kernel::test_db::create_database(&live_url, true).await;
    kernel::test_db::create_database(&restore_url, true).await;

    let live_db = PgPoolOptions::new()
        .max_connections(2)
        .connect(&live_url)
        .await
        .expect("live db");
    kernel::MIGRATOR.run(&live_db).await.expect("live migrations");

    // Restored backup only has migrations strictly before 2018_groups (no group tables).
    let restore_db = PgPoolOptions::new()
        .max_connections(2)
        .connect(&restore_url)
        .await
        .expect("restore db");
    let pre_2018 = Migrator::with_migrations(
        kernel::MIGRATOR
            .migrations
            .iter()
            .filter(|m| m.version < 2018)
            .cloned()
            .collect(),
    );
    pre_2018.run(&restore_db).await.expect("pre-2018 migrations");

    let has_groups: Option<String> = sqlx::query_scalar("SELECT to_regclass('groups')::text")
        .fetch_one(&restore_db)
        .await
        .expect("regclass");
    assert!(has_groups.is_none(), "pre-2018 backup must not have groups table");

    let user_keep = Uuid::new_v4();
    let user_revoked = Uuid::new_v4();
    let app_id = "legacy-app";
    let model_id = "legacy-model";
    for db in [&live_db, &restore_db] {
        for u in [user_keep, user_revoked] {
            sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, 'http://localhost:9090', $2, false)")
                .bind(u)
                .bind(format!("sub-{u}"))
                .execute(db)
                .await
                .expect("principal");
        }
        sqlx::query("INSERT INTO apps (id, display_name, enabled) VALUES ($1, $1, true)")
            .bind(app_id)
            .execute(db)
            .await
            .expect("app");
        sqlx::query("INSERT INTO resources (id, kind, display_name, enabled, current_revision) VALUES ($1, 'model', $1, true, 1)")
            .bind(model_id)
            .execute(db)
            .await
            .expect("resource");
    }

    // Live DB has a current group plus ONLY user_keep's direct grants (user_revoked was revoked).
    sqlx::query("INSERT INTO groups (id, display_name) VALUES ('live-team', 'Live Team')")
        .execute(&live_db)
        .await
        .expect("live group");
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(user_keep)
        .bind(app_id)
        .execute(&live_db)
        .await
        .expect("live keep app");
    sqlx::query("INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.generate')")
        .bind(user_keep)
        .bind(model_id)
        .execute(&live_db)
        .await
        .expect("live keep res");

    // Pre-2018 backup still has BOTH users' direct grants.
    for u in [user_keep, user_revoked] {
        sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
            .bind(u)
            .bind(app_id)
            .execute(&restore_db)
            .await
            .expect("restore app");
        sqlx::query("INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.generate')")
            .bind(u)
            .bind(model_id)
            .execute(&restore_db)
            .await
            .expect("restore res");
    }

    // Read live state (including live group rows) and apply to the pre-2018 restored DB.
    let live_inserts: Vec<String> = sqlx::query_scalar(READ_SQL)
        .fetch_all(&live_db)
        .await
        .expect("revocations-read.sql");
    assert!(
        live_inserts.iter().any(|s| s.contains("live-team")),
        "live snapshot should include group rows"
    );

    let mut conn = restore_db.acquire().await.expect("restore conn");
    apply_live_and_revocations(&mut conn, &live_inserts).await;

    let revoked_app_survived: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM user_app_access WHERE principal_id = $1 AND app_id = $2)",
    )
    .bind(user_revoked)
    .bind(app_id)
    .fetch_one(&mut *conn)
    .await
    .expect("check revoked app");
    let revoked_res_survived: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM user_resource_grants WHERE principal_id = $1 AND resource_id = $2)",
    )
    .bind(user_revoked)
    .bind(model_id)
    .fetch_one(&mut *conn)
    .await
    .expect("check revoked res");
    let kept_app_survived: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM user_app_access WHERE principal_id = $1 AND app_id = $2)",
    )
    .bind(user_keep)
    .bind(app_id)
    .fetch_one(&mut *conn)
    .await
    .expect("check kept app");

    assert!(!revoked_app_survived, "revoked direct app grant must be removed");
    assert!(
        !revoked_res_survived,
        "revoked direct resource grant must be removed"
    );
    assert!(kept_app_survived, "active direct app grant must survive");
}

#[tokio::test]
async fn recovery_revocation_sql_keeps_conversation_storage_opt_outs() {
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_revocation_recovery".into());
    let url = format!("{base}_threads");
    kernel::test_db::create_database(&url, true).await;
    let db = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("threads db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    // Live state: one app opted out after the snapshot (the opt-out bumped its generation), one
    // cycled off then on (storing again, at a higher generation).
    sqlx::query(
        "INSERT INTO apps (id, display_name, enabled, store_threads, threads_generation)
         VALUES ('opted-out', 'o', true, false, 3), ('cycled', 'c', true, true, 5),
                ('off-same', 's', true, false, 4)",
    )
    .execute(&db)
    .await
    .expect("live apps");
    let inserts: Vec<String> = sqlx::query_scalar(READ_SQL)
        .fetch_all(&db)
        .await
        .expect("revocations-read.sql");

    // Snapshot state: both apps stored conversations at their older generations, and an app that is
    // gone from live still stores them.
    sqlx::query("UPDATE apps SET store_threads = true, threads_generation = 2 WHERE id = 'opted-out'")
        .execute(&db)
        .await
        .expect("snapshot opted-out");
    sqlx::query("UPDATE apps SET store_threads = true WHERE id = 'off-same'")
        .execute(&db)
        .await
        .expect("snapshot off-same");
    sqlx::query("UPDATE apps SET threads_generation = 4 WHERE id = 'cycled'")
        .execute(&db)
        .await
        .expect("snapshot cycled");
    sqlx::query(
        "INSERT INTO apps (id, display_name, enabled, store_threads, threads_generation)
         VALUES ('gone', 'g', true, true, 7)",
    )
    .execute(&db)
    .await
    .expect("snapshot-only app");

    let mut conn = db.acquire().await.expect("conn");
    apply_live_and_revocations(&mut conn, &inserts).await;

    let apps: Vec<(String, bool, i64)> =
        sqlx::query_as("SELECT id, store_threads, threads_generation FROM apps ORDER BY id")
            .fetch_all(&mut *conn)
            .await
            .expect("check apps");
    assert_eq!(
        apps,
        vec![
            ("cycled".into(), true, 5),
            ("gone".into(), false, 8),
            ("off-same".into(), false, 4),
            ("opted-out".into(), false, 3),
        ],
        "a restore must keep live opt-outs and never reuse an older conversation generation"
    );

    // A live database left before 2020_threads by a failed upgrade can still be read.
    sqlx::query("ALTER TABLE apps DROP COLUMN store_threads, DROP COLUMN threads_generation")
        .execute(&db)
        .await
        .expect("pre-2020 live apps");
    let inserts: Vec<String> = sqlx::query_scalar(READ_SQL)
        .fetch_all(&db)
        .await
        .expect("revocations-read.sql on a pre-2020 live database");
    assert!(inserts.iter().all(|row| !row.contains("apps.threads")));
}

#[tokio::test]
async fn recovery_revocation_sql_keeps_active_guardrail_locks() {
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_revocation_recovery".into());
    let url = format!("{base}_locks");
    kernel::test_db::create_database(&url, true).await;
    let db = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("locks db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    // Live: 'new' was locked after the snapshot, 'longer' holds a later lock than the copy does,
    // 'shorter' an earlier one, 'cleared' was unlocked, and 'gone' is an app the copy lacks.
    sqlx::raw_sql(
        r"INSERT INTO principals (id, issuer, subject) VALUES (gen_random_uuid(), 'http://localhost:9090', 'locked');
          INSERT INTO apps (id, display_name, enabled)
            SELECT a, a, true FROM unnest(ARRAY['new', 'longer', 'shorter', 'cleared', 'gone']) a;
          INSERT INTO guardrail_policies (id, display_name, stage, action, rules)
            VALUES ('pii', 'PII', 'both', 'block', '[]');
          INSERT INTO guardrail_locks (id, policy_id, app_id, principal_id, reason, locked_until, cleared_at)
            SELECT gen_random_uuid(), 'pii', a.id, p.id, 'it''s \ locked',
                   now() + interval '20 days 1.234567 seconds', CASE WHEN a.id = 'cleared' THEN now() END
              FROM apps a, principals p;
          CREATE TABLE live_locks AS SELECT * FROM guardrail_locks",
    )
    .execute(&db)
    .await
    .expect("live locks");
    let inserts: Vec<String> = sqlx::query_scalar(READ_SQL)
        .fetch_all(&db)
        .await
        .expect("revocations-read.sql");
    sqlx::raw_sql(
        "DELETE FROM guardrail_locks WHERE app_id = 'new';
         DELETE FROM apps WHERE id = 'gone';
         UPDATE guardrail_locks SET id = gen_random_uuid(), cleared_at = NULL, locked_until = now() + CASE app_id
           WHEN 'longer' THEN interval '1 day' ELSE interval '29 days' END;
         CREATE TABLE copy_locks AS SELECT * FROM guardrail_locks",
    )
    .execute(&db)
    .await
    .expect("snapshot locks");

    let mut conn = db.acquire().await.expect("conn");
    apply_live_and_revocations(&mut conn, &inserts).await;

    // One active lock per app: the live expiry for the first two, the copy's own for the others.
    let locks: Vec<(String, bool, bool)> = sqlx::query_as(
        r"SELECT x.app_id, x.locked_until = l.locked_until AND x.reason = l.reason,
                 EXISTS (SELECT 1 FROM copy_locks c WHERE c.id = x.id AND c.locked_until = x.locked_until)
            FROM guardrail_locks x JOIN live_locks l USING (app_id, principal_id, policy_id)
           WHERE x.cleared_at IS NULL AND x.locked_until > now() ORDER BY 1",
    )
    .fetch_all(&mut *conn)
    .await
    .expect("check locks");
    assert_eq!(
        locks,
        vec![
            ("cleared".into(), false, true),
            ("longer".into(), true, false),
            ("new".into(), true, false),
            ("shorter".into(), false, true),
        ],
        "a restore must keep live locks to their original expiry"
    );

    // A backup without the policy, then without the table, cannot hold the lock: recovery refuses.
    for missing in ["DELETE FROM guardrail_policies", "DROP TABLE guardrail_locks"] {
        sqlx::raw_sql(missing)
            .execute(&mut *conn)
            .await
            .expect("older copy");
        let err = sqlx::query("SELECT pg_temp.apply_revocations()")
            .execute(&mut *conn)
            .await
            .expect_err("a lock the copy cannot hold must fail recovery")
            .to_string();
        assert!(err.contains("active guardrail lock"), "{missing}: {err}");
    }
}
