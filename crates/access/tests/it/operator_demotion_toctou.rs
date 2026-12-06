//! Isolated database regression test proving a concurrently demoted operator fails closed with
//! `403 actor_not_operator` before the `last_operator` check fires. Uses a dedicated database via
//! `env_isolated()` so `principals.is_operator` holds strictly the two test operators.

use axum::http::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::support::{Env, env_isolated};

async fn principal_id(e: &Env, cookie: &str) -> Uuid {
    e.get(&e.mgmt, "/api/v1/me", cookie).await.body["principal"]["id"]
        .as_str()
        .expect("principal id")
        .parse()
        .expect("uuid")
}

#[tokio::test]
async fn demoted_operator_toctou_fails_closed_before_last_operator_check() {
    let e = env_isolated().await;
    let op_a = e.login(&e.mgmt, "operator-1").await;
    let op_b_login = e.login(&e.mgmt, "user-1").await;
    let id_a = principal_id(&e, &op_a.cookie).await;
    let id_b = principal_id(&e, &op_b_login.cookie).await;

    let promote = e
        .mutate(
            Method::PATCH,
            &e.mgmt,
            &format!("/api/v1/admin/principals/{id_b}"),
            &op_a,
            json!({ "is_operator": true }),
        )
        .await;
    assert_eq!(promote.status, 200, "promote B: {:?}", promote.body);

    let ops: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM principals WHERE is_operator ORDER BY id")
        .fetch_all(&e.kernel.db)
        .await
        .expect("list operators before demotion");
    assert_eq!(ops.len(), 2, "isolated db must have only A and B: {ops:?}");
    assert!(ops.contains(&id_a) && ops.contains(&id_b));

    // Hold a row lock demoting operator A inside an uncommitted transaction. A's PATCH passes the
    // pre-tx Operator extractor against the committed snapshot, then blocks on SELECT ... FOR UPDATE.
    let mut locker = e.kernel.db.begin().await.expect("begin locker");
    let locker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *locker)
        .await
        .expect("locker pid");
    sqlx::query("UPDATE principals SET is_operator = false WHERE id = $1")
        .bind(id_a)
        .execute(&mut *locker)
        .await
        .expect("demote A in uncommitted tx");

    let path = format!("/api/v1/admin/principals/{id_b}");
    let (tx_done, mut rx_done) = tokio::sync::oneshot::channel::<()>();
    let req_fut = async {
        let resp = e
            .mutate(
                Method::PATCH,
                &e.mgmt,
                &path,
                &op_a,
                json!({ "is_operator": false }),
            )
            .await;
        let _ = tx_done.send(());
        resp
    };
    let unlock_fut = async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut saw_blocked = false;
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(locker_pid)
            .fetch_one(&e.kernel.db)
            .await
            .expect("poll blocking pids");
            if blocked {
                saw_blocked = true;
                break;
            }
            if rx_done.try_recv().is_ok() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for PATCH to block on FOR UPDATE"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        locker.commit().await.expect("commit demotion");
        assert!(saw_blocked, "PATCH must block on FOR UPDATE before commit");
    };
    let (res, ()) = tokio::join!(req_fut, unlock_fut);

    assert_eq!(
        (res.status, res.code()),
        (403, "forbidden"),
        "body: {:?}",
        res.body
    );
    let remaining: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM principals WHERE is_operator ORDER BY id")
        .fetch_all(&e.kernel.db)
        .await
        .expect("list remaining operators");
    assert_eq!(
        remaining,
        vec![id_b],
        "B must be the sole remaining operator so last_operator check would have fired 409"
    );

    let reasons: Vec<Value> = sqlx::query_scalar(
        "SELECT detail FROM audit_events
          WHERE actor_principal = $1
            AND action = 'principal.update'
            AND target_kind = 'principal'
            AND target_id = $2
            AND outcome = 'refused'",
    )
    .bind(id_a)
    .bind(id_b.to_string())
    .fetch_all(&e.kernel.db)
    .await
    .expect("refusal audit");
    assert_eq!(
        reasons,
        vec![json!({ "is_operator": false, "reason": "actor_not_operator" })]
    );
}
