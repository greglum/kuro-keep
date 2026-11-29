//! End-to-end OIDC group sync contract tests against real PostgreSQL and RS256-signed fixture
//! ID tokens: syncs only pre-created groups, never auto-creates groups or promotes operators,
//! preserves manual memberships, and revokes stale OIDC memberships when omitted.

mod support;

use axum::http::Method;
use serde_json::json;
use support::env_with_groups_claim;
use uuid::Uuid;

#[tokio::test]
async fn oidc_group_sync_reconciles_precreated_groups_without_touching_manual_or_operator_roles() {
    let e = env_with_groups_claim(Some("groups")).await;

    let op = e.login(&e.mgmt, "operator-1").await;
    let eng_group = format!("eng-{}", e.suffix);
    let manual_group = format!("man-{}", e.suffix);
    let unknown_group = format!("ghost-{}", e.suffix);

    for (id, name) in [(&eng_group, "Engineering"), (&manual_group, "Manual Team")] {
        let r = e
            .mutate(
                Method::POST,
                &e.mgmt,
                "/api/v1/admin/groups",
                &op,
                json!({ "id": id, "display_name": name }),
            )
            .await;
        assert_eq!(r.status, 201, "create {id}: {:?}", r.body);
    }

    // Login 1: ID token carries one pre-created group and one unknown group.
    let (url, binding) = e.start(&e.mgmt).await;
    let url_with_groups = format!("{url}&groups={eng_group},{unknown_group}");
    let cb = e.authorize(&url_with_groups, "user-1").await;
    let done = e.finish(&e.mgmt, &cb, Some(&binding)).await;
    assert_eq!(done.status, 302);
    let user_cookie = done.cookie("mw_session").expect("cookie");
    let me = e.get(&e.mgmt, "/api/v1/me", &user_cookie).await;
    assert_eq!(me.status, 200);
    assert_eq!(
        me.body["is_operator"], false,
        "OIDC groups never promote operators"
    );
    let user_id: Uuid = me.body["principal"]["id"]
        .as_str()
        .expect("principal id")
        .parse()
        .expect("uuid");

    // Pre-created group gained an oidc membership; unknown group was NOT created.
    let memberships: Vec<(String, String)> = sqlx::query_as(
        "SELECT group_id, source FROM group_members WHERE principal_id = $1 ORDER BY group_id",
    )
    .bind(user_id)
    .fetch_all(&e.kernel.db)
    .await
    .expect("memberships");
    assert_eq!(memberships, vec![(eng_group.clone(), "oidc".into())]);
    let ghost_exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM groups WHERE id = $1)")
        .bind(&unknown_group)
        .fetch_one(&e.kernel.db)
        .await
        .expect("ghost check");
    assert!(!ghost_exists, "OIDC sync must never auto-create groups");

    // Operator manually adds user-1 to manual_group.
    let add = e
        .mutate(
            Method::POST,
            &e.mgmt,
            &format!("/api/v1/admin/groups/{manual_group}/members"),
            &op,
            json!({ "principal_id": user_id }),
        )
        .await;
    assert_eq!(add.status, 201, "add manual: {:?}", add.body);
    assert_eq!(add.body["promoted_from_oidc"], false);

    // Login 2: ID token omits the groups claim completely -> stale oidc membership is revoked,
    // while manual membership is preserved.
    let (url2, binding2) = e.start(&e.mgmt).await;
    let cb2 = e.authorize(&url2, "user-1").await;
    let done2 = e.finish(&e.mgmt, &cb2, Some(&binding2)).await;
    assert_eq!(done2.status, 302);

    let memberships2: Vec<(String, String)> = sqlx::query_as(
        "SELECT group_id, source FROM group_members WHERE principal_id = $1 ORDER BY group_id",
    )
    .bind(user_id)
    .fetch_all(&e.kernel.db)
    .await
    .expect("memberships after revoke");
    assert_eq!(memberships2, vec![(manual_group.clone(), "manual".into())]);

    // Login 3: ID token grants eng_group again, then operator promotes eng_group to manual;
    // Login 4 with empty groups preserves both manual memberships.
    let (url3, binding3) = e.start(&e.mgmt).await;
    let cb3 = e.authorize(&format!("{url3}&groups={eng_group}"), "user-1").await;
    assert_eq!(e.finish(&e.mgmt, &cb3, Some(&binding3)).await.status, 302);
    let promote = e
        .mutate(
            Method::POST,
            &e.mgmt,
            &format!("/api/v1/admin/groups/{eng_group}/members"),
            &op,
            json!({ "principal_id": user_id }),
        )
        .await;
    assert_eq!(promote.status, 200, "promote oidc->manual: {:?}", promote.body);
    assert_eq!(promote.body["changed"], true);
    assert_eq!(promote.body["promoted_from_oidc"], true);

    let (url4, binding4) = e.start(&e.mgmt).await;
    let cb4 = e.authorize(&url4, "user-1").await;
    assert_eq!(e.finish(&e.mgmt, &cb4, Some(&binding4)).await.status, 302);

    let memberships4: Vec<(String, String)> = sqlx::query_as(
        "SELECT group_id, source FROM group_members WHERE principal_id = $1 ORDER BY group_id",
    )
    .bind(user_id)
    .fetch_all(&e.kernel.db)
    .await
    .expect("memberships after promotion");
    let mut expected = vec![
        (eng_group.clone(), "manual".into()),
        (manual_group.clone(), "manual".into()),
    ];
    expected.sort();
    assert_eq!(memberships4, expected);
}
