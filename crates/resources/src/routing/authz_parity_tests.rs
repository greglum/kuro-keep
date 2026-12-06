//! Real-Postgres parity check: the batched candidate query must accept exactly the targets that
//! `kernel::authz::authorize` accepts, with the same revision, across every grant shape.

use kernel::{
    Code,
    authz::{Operation, authorize},
};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

use super::resolve_authorized_candidates;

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
async fn resolved_candidates_match_kernel_authorize() {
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
          INSERT INTO model_routes (id, display_name, app_id, strategy, enabled, targets) VALUES
            ('{t}-route', 'Scoped', '{t}-a', 'failover', true,
             '[{{"resource_id": "{t}-grp"}}, {{"resource_id": "{t}-nouser"}}, {{"resource_id": "{t}-ok"}}]'),
            ('{t}-all-route', 'All', NULL, 'failover', true,
             '[{{"resource_id": "{t}-grp"}}, {{"resource_id": "{t}-dis"}}, {{"resource_id": "{t}-sql"}},
               {{"resource_id": "{t}-noapp"}}, {{"resource_id": "{t}-nouser"}}, {{"resource_id": "{t}-embed"}},
               {{"resource_id": "{t}-missing"}}, {{"resource_id": "{t}-ok"}}]'),
            ('{t}-off-route', 'Off', NULL, 'failover', false, '[{{"resource_id": "{t}-ok"}}]'),
            ('{t}-empty-route', 'Empty', NULL, 'failover', true, '[]'::jsonb),
            ('{t}-dup-route', 'Duplicate', NULL, 'failover', true,
             '[{{"resource_id": "{t}-ok"}}, {{"resource_id": "{t}-ok"}}]');"#
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed))
        .execute(&db)
        .await
        .expect("seed");

    let ids = ["grp", "dis", "sql", "noapp", "nouser", "embed", "missing", "ok"]
        .map(|suffix| format!("{t}-{suffix}"));
    let all_route = format!("{t}-all-route");
    let mut conn = db.acquire().await.expect("conn");
    for suffix in ["a", "g", "off", "none"] {
        let app = format!("{t}-{suffix}");
        let mut authorized = Vec::new();
        for id in &ids {
            let revision = match authorize(&mut conn, p, &app, id, Operation::ModelGenerate).await {
                Ok(snap) => {
                    authorized.push((id.clone(), snap.resource_revision));
                    Some(snap.resource_revision)
                }
                Err(err) => {
                    assert_eq!(err.code, Code::Forbidden, "authorize {id} in {app}");
                    None
                }
            };
            let plan = resolve_authorized_candidates(&db, &app, p, id)
                .await
                .expect("direct lookup");
            let targets: Vec<_> = revision.map(|_| id.clone()).into_iter().collect();
            assert_eq!(plan.route_id, None, "direct lookup for {id} in {app}");
            assert_eq!(plan.primary_revision, revision, "revision for {id} in {app}");
            assert_eq!(plan.targets, targets, "targets for {id} in {app}");
        }
        let expected = if matches!(suffix, "a" | "g") {
            vec![(format!("{t}-grp"), 1), (format!("{t}-ok"), 3)]
        } else {
            Vec::new()
        };
        assert_eq!(authorized, expected, "authorized set for app {app}");

        let plan = resolve_authorized_candidates(&db, &app, p, &all_route)
            .await
            .expect("global route");
        let targets: Vec<_> = authorized.into_iter().map(|(id, _)| id).collect();
        assert_eq!(plan.route_id.as_deref(), Some(all_route.as_str()));
        assert_eq!(plan.primary_revision, None);
        assert_eq!(plan.targets, targets, "ordered route targets for {app}");
    }
    drop(conn);

    let app = format!("{t}-a");
    let route = format!("{t}-route");
    let plan = resolve_authorized_candidates(&db, &app, p, &route)
        .await
        .expect("route");
    assert_eq!(plan.route_id.as_deref(), Some(route.as_str()));
    assert_eq!(plan.targets, vec![format!("{t}-grp"), format!("{t}-ok")]);
    assert_eq!(plan.primary_revision, None);

    for (id, app) in [("route", "g"), ("off-route", "a"), ("empty-route", "a")] {
        let plan = resolve_authorized_candidates(&db, &format!("{t}-{app}"), p, &format!("{t}-{id}"))
            .await
            .expect("fallback to direct lookup");
        assert_eq!(plan.route_id, None, "fallback for {id} in {app}");
        assert_eq!(plan.primary_revision, None);
        assert!(plan.targets.is_empty());
    }

    let dup_route = format!("{t}-dup-route");
    let plan = resolve_authorized_candidates(&db, &app, p, &dup_route)
        .await
        .expect("duplicate targets");
    assert_eq!(plan.route_id.as_deref(), Some(dup_route.as_str()));
    assert_eq!(plan.primary_revision, None);
    assert_eq!(plan.targets, vec![format!("{t}-ok"), format!("{t}-ok")]);
}
