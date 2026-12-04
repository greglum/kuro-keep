//! Real-Postgres parity check: the batched candidate query must accept exactly the targets that
//! `kernel::authz::authorize` accepts, with the same revision, across every grant shape.

use std::collections::BTreeMap;

use kernel::authz::{Operation, authorize};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

use super::{authorized_revisions, resolve_authorized_candidates};

async fn pool() -> PgPool {
    let url = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    kernel::test_db::create_database(&url, false).await;
    let db = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect test db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");
    db
}

#[tokio::test]
async fn batched_candidates_match_kernel_authorize() {
    let db = pool().await;
    let t = format!("pa{}", &Uuid::now_v7().simple().to_string()[20..]);
    let p = Uuid::now_v7();
    let gen_op = Operation::ModelGenerate.as_str();
    // Apps: user access, group-only access, disabled with access, enabled without access.
    // Resources: `ok` (user grant, revision 3), `grp` (group grant), `dis` (disabled), `sql` (wrong
    // kind), `noapp` (no app grant), `nouser` (no user or group grant), `embed` (other operation).
    let seed = format!(
        r#"INSERT INTO principals (id, issuer, subject) VALUES ('{p}', 'https://issuer.test', '{t}');
          INSERT INTO groups (id, display_name) VALUES ('{t}-grp', 'G');
          INSERT INTO group_members (group_id, principal_id) VALUES ('{t}-grp', '{p}');
          INSERT INTO apps (id, display_name, enabled) VALUES
            ('{t}-a', 'A', true), ('{t}-g', 'G', true), ('{t}-off', 'Off', false), ('{t}-none', 'None', true);
          INSERT INTO user_app_access (principal_id, app_id) VALUES ('{p}', '{t}-a'), ('{p}', '{t}-off');
          INSERT INTO group_app_access (group_id, app_id) VALUES ('{t}-grp', '{t}-g');
          INSERT INTO resources (id, kind, display_name, enabled, current_revision) VALUES
            ('{t}-ok', 'model', 'r', true, 3), ('{t}-grp', 'model', 'r', true, 1),
            ('{t}-dis', 'model', 'r', false, 1), ('{t}-sql', 'sql', 'r', true, 1),
            ('{t}-noapp', 'model', 'r', true, 1), ('{t}-nouser', 'model', 'r', true, 1),
            ('{t}-embed', 'model', 'r', true, 1);
          INSERT INTO app_resource_grants (app_id, resource_id, operation)
            SELECT a, r, '{gen_op}'
              FROM unnest(ARRAY['{t}-a', '{t}-g', '{t}-off', '{t}-none']) a,
                   unnest(ARRAY['{t}-ok', '{t}-grp', '{t}-dis', '{t}-sql', '{t}-nouser']) r;
          INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ('{t}-a', '{t}-embed', 'model.embed');
          INSERT INTO user_resource_grants (principal_id, resource_id, operation)
            SELECT '{p}', r, '{gen_op}' FROM unnest(ARRAY['{t}-ok', '{t}-dis', '{t}-sql', '{t}-noapp']) r;
          INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ('{p}', '{t}-embed', 'model.embed');
          INSERT INTO group_resource_grants (group_id, resource_id, operation) VALUES ('{t}-grp', '{t}-grp', '{gen_op}');
          INSERT INTO model_routes (id, display_name, app_id, strategy, targets) VALUES
            ('{t}-route', 'R', '{t}-a', 'failover',
             '[{{"resource_id": "{t}-grp"}}, {{"resource_id": "{t}-nouser"}}, {{"resource_id": "{t}-ok"}}]');"#
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed))
        .execute(&db)
        .await
        .expect("seed");

    let ids: Vec<String> = ["ok", "grp", "dis", "sql", "noapp", "nouser", "embed", "missing"]
        .iter()
        .map(|s| format!("{t}-{s}"))
        .collect();
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut conn = db.acquire().await.expect("conn");
    for app in ["a", "g", "off", "none"].map(|a| format!("{t}-{a}")) {
        let batch: BTreeMap<String, i32> =
            authorized_revisions(&db, p, &app, &id_refs, Operation::ModelGenerate)
                .await
                .expect("batch")
                .into_iter()
                .collect();
        let mut single = BTreeMap::new();
        for id in &ids {
            if let Ok(snap) = authorize(&mut conn, p, &app, id, Operation::ModelGenerate).await {
                single.insert(id.clone(), snap.resource_revision);
            }
        }
        assert_eq!(batch, single, "parity for app {app}");
        let expected: BTreeMap<String, i32> = if app.ends_with("-a") || app.ends_with("-g") {
            [(format!("{t}-ok"), 3), (format!("{t}-grp"), 1)].into()
        } else {
            BTreeMap::new()
        };
        assert_eq!(batch, expected, "authorized set for app {app}");
    }
    drop(conn);

    // A route keeps its own target order and drops ungranted targets; a direct id carries its
    // revision for idempotency hashing.
    let app = format!("{t}-a");
    let route = format!("{t}-route");
    let plan = resolve_authorized_candidates(&db, &app, p, &route)
        .await
        .expect("route");
    assert_eq!(plan.route_id.as_deref(), Some(route.as_str()));
    assert_eq!(plan.targets, vec![format!("{t}-grp"), format!("{t}-ok")]);
    assert_eq!(plan.primary_revision, None);
    let direct = resolve_authorized_candidates(&db, &app, p, &format!("{t}-ok"))
        .await
        .expect("direct");
    assert_eq!((direct.route_id, direct.primary_revision), (None, Some(3)));
    let denied = resolve_authorized_candidates(&db, &format!("{t}-none"), p, &format!("{t}-ok"))
        .await
        .expect("no access");
    assert!(denied.targets.is_empty() && denied.primary_revision.is_none());
}
