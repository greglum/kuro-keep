//! Recovery revocation SQL (`deploy/host/revocations-{read,apply}.sql`) for principal restrictions:
//! a principal disabled on live after the backup ends disabled in the restored copy, matched by
//! its sign-in identity, and a disable in the copy is never lost to a later enable on live. A
//! disabled identity the copy lacks is added disabled. A live database from before migration 1002
//! still reads, and a copy from before 1002 refuses rather than drop a live disable. A copy left
//! with no enabled operator warns, and the `bootstrap-operator` CLI enables one again.
//! Operator demotions and active locks also survive a change of principal UUID.

use std::sync::Arc;

use kernel::{Config, Kernel};
use sqlx::{PgPool, migrate::Migrator, postgres::PgPoolOptions, types::Uuid};

const READ_SQL: &str = include_str!("../../../../deploy/host/revocations-read.sql");
const APPLY_SQL: &str = include_str!("../../../../deploy/host/revocations-apply.sql");

/// A database at every migration, or at every migration but 1002_principal_disabled.
async fn database(suffix: &str, without_1002: bool) -> PgPool {
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_principal_disable_recovery".into());
    let name = format!("mw_prindis_{suffix}_{}", Uuid::new_v4().simple());
    let url = kernel::test_db::create_isolated_database(&base, &name).await;
    let db = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect");
    let migrations = kernel::MIGRATOR
        .migrations
        .iter()
        .filter(|m| !(without_1002 && m.version == 1002))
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

async fn read(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(READ_SQL)
        .fetch_all(db)
        .await
        .expect("revocations-read.sql")
}

/// Load the live rows into the copy and run the apply script as recovery.sh does.
async fn apply(db: &PgPool, live: &[String]) -> Result<String, sqlx::Error> {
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
    let define = APPLY_SQL.replace("SELECT pg_temp.apply_revocations();", "");
    sqlx::raw_sql(sqlx::AssertSqlSafe(define))
        .execute(&mut *conn)
        .await
        .expect("revocations-apply.sql");
    sqlx::query_scalar("SELECT pg_temp.apply_revocations()")
        .fetch_one(&mut *conn)
        .await
}

async fn add_principal(db: &PgPool, pid: &str) {
    exec(
        db,
        &format!(
            "INSERT INTO principals (id, issuer, subject, is_operator)
             VALUES ('{pid}', 'http://localhost:9090', 'sub-{pid}', false)"
        ),
    )
    .await;
}

async fn disabled_at(db: &PgPool, pid: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT to_char(disabled_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')
           FROM principals WHERE id = $1::uuid",
    )
    .bind(pid)
    .fetch_one(db)
    .await
    .expect("disabled_at")
}

#[tokio::test]
async fn principal_disabled_on_live_after_the_snapshot_stays_disabled_in_the_copy() {
    let db = database("current", false).await;
    let pid = Uuid::new_v4().to_string();
    add_principal(&db, &pid).await;
    // Live, after the backup: the principal is disabled.
    exec(
        &db,
        &format!("UPDATE principals SET disabled_at = '2026-01-02 03:04:05+00' WHERE id = '{pid}'"),
    )
    .await;
    let live = read(&db).await;
    // The restored copy is the backup: the principal is enabled.
    exec(&db, "UPDATE principals SET disabled_at = NULL").await;

    let summary = apply(&db, &live).await.expect("apply");
    assert_eq!(
        disabled_at(&db, &pid).await.as_deref(),
        Some("2026-01-02 03:04:05"),
        "{summary}"
    );
    assert!(summary.contains("1 principal(s) disabled"), "{summary}");
    let again = apply(&db, &live).await.expect("apply again");
    assert!(again.contains("0 principal(s) disabled"), "{again}");

    // Disable wins: live enabled the principal again, but the copy's disable stays.
    exec(&db, "UPDATE principals SET disabled_at = NULL").await;
    let live = read(&db).await;
    exec(
        &db,
        &format!("UPDATE principals SET disabled_at = '2026-03-04 00:00:00+00' WHERE id = '{pid}'"),
    )
    .await;
    apply(&db, &live).await.expect("apply after enable");
    assert_eq!(
        disabled_at(&db, &pid).await.as_deref(),
        Some("2026-03-04 00:00:00")
    );
}

#[tokio::test]
async fn principal_disables_read_a_live_database_from_before_1002() {
    let live = database("live_pre1002", true).await;
    let pid = Uuid::new_v4().to_string();
    add_principal(&live, &pid).await;
    let rows = read(&live).await;
    assert!(
        !rows.iter().any(|r| r.contains("principals.disabled")),
        "{rows:?}"
    );

    let copy = database("copy_current", false).await;
    add_principal(&copy, &pid).await;
    let summary = apply(&copy, &rows).await.expect("apply");
    assert!(summary.contains("0 principal(s) disabled"), "{summary}");
    assert_eq!(disabled_at(&copy, &pid).await, None);
}

#[tokio::test]
async fn principal_disable_refuses_a_copy_from_before_1002() {
    let live = database("live_current", false).await;
    let (held, gone) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
    add_principal(&live, &held).await;
    add_principal(&live, &gone).await;
    exec(&live, "UPDATE principals SET disabled_at = now()").await;
    let rows = read(&live).await;

    // A principal the copy lacks counts too: its next sign-in would recreate it enabled.
    let copy = database("copy_pre1002", true).await;
    add_principal(&copy, &held).await;
    let err = apply(&copy, &rows)
        .await
        .expect_err("copy cannot hold the disable");
    let msg = err.to_string();
    assert!(msg.contains("migration 1002"), "{msg}");
    assert!(msg.contains(&held) && msg.contains(&gone), "{msg}");
}

#[tokio::test]
async fn principal_disable_matches_the_sign_in_identity_and_adds_a_missing_one() {
    let db = database("identity", false).await;
    let (pid, fresh, copy_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    add_principal(&db, &pid.to_string()).await;
    add_principal(&db, &fresh.to_string()).await;
    exec(
        &db,
        "UPDATE principals SET disabled_at = '2026-01-02 03:04:05+00'",
    )
    .await;
    let live = read(&db).await;
    // The copy holds the first identity under another id (an earlier sign-in) and lacks the
    // second, first seen on live after the backup.
    exec(
        &db,
        &format!(
            "DELETE FROM principals;
             INSERT INTO principals (id, issuer, subject) VALUES ('{copy_id}', 'http://localhost:9090', 'sub-{pid}')"
        ),
    )
    .await;

    let summary = apply(&db, &live).await.expect("apply");
    let added: Option<(Option<String>, bool)> = sqlx::query_as(
        "SELECT to_char(disabled_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS'), is_operator
           FROM principals WHERE issuer = 'http://localhost:9090' AND subject = $1",
    )
    .bind(format!("sub-{fresh}"))
    .fetch_optional(&db)
    .await
    .expect("added");
    let at = Some("2026-01-02 03:04:05".to_owned());
    assert_eq!(
        (disabled_at(&db, &copy_id.to_string()).await, added),
        (at.clone(), Some((at, false))),
        "{summary}"
    );
    assert!(summary.contains("2 principal(s) disabled"), "{summary}");
    let again = apply(&db, &live).await.expect("apply again");
    assert!(again.contains("0 principal(s) disabled"), "{again}");
}

#[tokio::test]
async fn operator_demotion_and_active_lock_survive_a_different_principal_id() {
    let db = database("demotion_and_lock", false).await;
    let (pid, copy_id, legacy_id, lock_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    add_principal(&db, &pid.to_string()).await;
    exec(
        &db,
        &format!(
            "INSERT INTO apps (id, display_name) VALUES ('rec-app', 'Recovery');
             INSERT INTO guardrail_policies (id, display_name, stage, action, rules)
               VALUES ('rec-policy', 'Recovery', 'both', 'block', '[]');
             INSERT INTO guardrail_locks (id, policy_id, app_id, principal_id, reason, locked_until)
               VALUES ('{lock_id}', 'rec-policy', 'rec-app', '{pid}', 'live lock', now() + interval '1 day')"
        ),
    )
    .await;
    let live_expiry: String = sqlx::query_scalar("SELECT locked_until::text FROM guardrail_locks")
        .fetch_one(&db)
        .await
        .expect("live lock expiry");
    let mut live = read(&db).await;
    live.push(format!(
        "INSERT INTO pg_temp.live VALUES ('principals.off', '{legacy_id}')"
    ));

    // The copy holds the live identity under another UUID and a cleared copy of the same lock.
    // The old UUID still exists under another identity, so the lock has two possible matches.
    exec(
        &db,
        &format!(
            "UPDATE principals SET subject = 'old-subject', is_operator = true;
             INSERT INTO principals (id, issuer, subject, is_operator) VALUES
               ('{copy_id}', 'http://localhost:9090', 'sub-{pid}', true),
               ('{legacy_id}', 'http://localhost:9090', 'legacy-subject', true);
             UPDATE guardrail_locks SET cleared_at = now(), cleared_by = '{pid}', reason = 'copy lock',
                                       locked_until = now() - interval '1 day'"
        ),
    )
    .await;

    for (demoted, carried) in [(3, 1), (0, 0)] {
        let summary = apply(&db, &live).await.expect("apply");
        assert!(
            summary.contains(&format!("{demoted} operator(s) demoted")),
            "{summary}"
        );
        assert!(
            summary.contains(&format!("{carried} guardrail lock(s) carried over")),
            "{summary}"
        );
        let operator: bool = sqlx::query_scalar("SELECT is_operator FROM principals WHERE id = $1")
            .bind(copy_id)
            .fetch_one(&db)
            .await
            .expect("restored operator flag");
        assert!(!operator);
        let locks: Vec<(Uuid, Uuid, String, String, Option<Uuid>)> = sqlx::query_as(
            "SELECT id, principal_id, locked_until::text, reason, cleared_by FROM guardrail_locks
              WHERE cleared_at IS NULL AND locked_until > now()",
        )
        .fetch_all(&db)
        .await
        .expect("restored active locks");
        assert_eq!(
            locks,
            [(lock_id, copy_id, live_expiry.clone(), "live lock".into(), None)]
        );
    }
}

#[tokio::test]
async fn no_enabled_operator_warns_and_bootstrap_operator_enables_one() {
    let db = database("no_operator", false).await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    add_principal(&db, &a.to_string()).await;
    add_principal(&db, &b.to_string()).await;
    // Live: A enabled, B disabled. The backup: A disabled, B enabled. Disable wins on both.
    exec(
        &db,
        &format!(
            "UPDATE principals SET is_operator = true, disabled_at = CASE WHEN id = '{b}' THEN now() END"
        ),
    )
    .await;
    let live = read(&db).await;
    exec(
        &db,
        &format!("UPDATE principals SET disabled_at = CASE WHEN id = '{a}' THEN now() END"),
    )
    .await;
    let summary = apply(&db, &live).await.expect("apply");
    assert!(
        summary.contains("WARNING: no enabled operator") && summary.contains("bootstrap-operator"),
        "{summary}"
    );

    let dir = std::env::temp_dir().join(format!("mw-principal-disable-{a}"));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let toml = format!(
        r#"
        listen = "127.0.0.1:0"
        database_url = "env:MW_TEST_UNUSED"
        artifacts_dir = "{d}/artifacts"
        staging_dir = "{d}/staging"
        console_dir = "{d}"
        connection_secrets_dir = "{d}"
        dev_insecure_cookies = true
        [oidc]
        issuer = "http://127.0.0.1:9"
        client_id = "middleware-test"
        [[origins]]
        host = "console.localhost"
        kind = "management"
        public_url = "http://console.localhost"
        "#,
        d = dir.display()
    );
    std::fs::write(dir.join("middleware.toml"), toml).expect("write config");
    let config = Config::load(&dir.join("middleware.toml")).expect("config");
    std::fs::remove_dir_all(&dir).expect("remove temp dir");
    let kernel = Kernel {
        config: Arc::new(config),
        db: db.clone(),
    };
    let id = access::bootstrap_operator(&kernel, "http://localhost:9090", &format!("sub-{a}"))
        .await
        .expect("bootstrap-operator");
    let enabled: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action = 'principal.enable' AND outcome = 'success'
            AND target_id = $1 AND detail ->> 'source' = 'cli'",
    )
    .bind(a.to_string())
    .fetch_one(&db)
    .await
    .expect("audit");
    assert_eq!(
        (id, disabled_at(&db, &a.to_string()).await, enabled),
        (a, None, 1)
    );
    let again = apply(&db, &live).await.expect("apply again");
    assert!(!again.contains("WARNING"), "{again}");
}
