use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::types::Uuid;

use super::env;

#[tokio::test]
async fn operator_token_cursor_pagination_and_locked_mint_eligibility() {
    let suffix = format!("p{}", &Uuid::new_v4().simple().to_string()[..8]);
    let e = env(&suffix).await;
    let op1 = e.principal("op-page-1", true).await;
    let op2 = e.principal("op-page-2", true).await;
    let cookie1 = e.cookie_login(op1).await;
    let cookie2 = e.cookie_login(op2).await;

    let mut ids = Vec::new();
    for idx in 1..=3 {
        let (st, created) = e
            .call_cookie(
                &cookie2,
                "post",
                "/api/v1/admin/operator-tokens",
                Some(json!({ "name": format!("tok-{idx}"), "scopes": ["admin.read"], "ttl_hours": 1 })),
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "{created}");
        ids.push(created["id"].as_str().expect("id").to_owned());
    }

    let (st1, page1) = e
        .call_cookie(&cookie2, "get", "/api/v1/admin/operator-tokens?limit=2", None)
        .await;
    assert_eq!(st1, StatusCode::OK, "{page1}");
    let items1 = page1["items"].as_array().expect("items1");
    assert_eq!(items1.len(), 2, "{page1}");
    let cursor = page1["next_cursor"].as_str().expect("next_cursor");

    let (st2, page2) = e
        .call_cookie(
            &cookie2,
            "get",
            &format!("/api/v1/admin/operator-tokens?limit=2&cursor={cursor}"),
            None,
        )
        .await;
    assert_eq!(st2, StatusCode::OK, "{page2}");
    let items2 = page2["items"].as_array().expect("items2");
    assert_eq!(items2.len(), 1, "{page2}");
    assert_eq!(page2["next_cursor"], Value::Null, "{page2}");

    let mut seen: Vec<String> = items1
        .iter()
        .chain(items2.iter())
        .map(|row| row["id"].as_str().expect("id").to_owned())
        .collect();
    seen.sort();
    ids.sort();
    assert_eq!(seen, ids);

    // Demote op2 mid-flight while holding a lock on principals row: create blocks until
    // demote commits, then refuses with 403 and inserts zero rows.
    let op3 = e.principal("op-page-3", true).await;
    let cookie3 = e.cookie_login(op3).await;
    let mut lock_tx = e.kernel.db.begin().await.expect("begin lock tx");
    sqlx::query("UPDATE principals SET is_operator = false WHERE id = $1")
        .bind(op3)
        .execute(&mut *lock_tx)
        .await
        .expect("demote inside tx");

    let e_ref = &e;
    let c3 = &cookie3;
    let mint_fut = e_ref.call_cookie(
        c3,
        "post",
        "/api/v1/admin/operator-tokens",
        Some(json!({ "name": "race-tok", "scopes": ["admin.read"] })),
    );
    let release_fut = async {
        let mut blocked = false;
        for _ in 0..200 {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM pg_stat_activity
                    WHERE datname = current_database()
                      AND wait_event_type = 'Lock'
                      AND state = 'active'
                      AND query ILIKE '%for share%'
                )",
            )
            .fetch_one(&e.kernel.db)
            .await
            .expect("poll pg_stat_activity");
            if waiting {
                blocked = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(blocked, "mint query did not block on principals FOR SHARE lock");
        lock_tx.commit().await.expect("commit demote");
    };
    let ((ms, mv), ()) = tokio::join!(mint_fut, release_fut);
    assert_eq!(ms, StatusCode::FORBIDDEN, "{mv}");
    let race_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM operator_tokens WHERE principal_id = $1")
        .bind(op3)
        .fetch_one(&e.kernel.db)
        .await
        .expect("count");
    assert_eq!(race_count, 0);

    // Disable op2: any subsequent mint with a stale cookie is also refused.
    let (ds, dv) = e
        .call_cookie(
            &cookie1,
            "post",
            &format!("/api/v1/admin/principals/{op2}/disable"),
            None,
        )
        .await;
    assert_eq!(ds, StatusCode::OK, "{dv}");
    let stale_cookie = e.cookie_login(op2).await;
    let (ms2, mv2) = e
        .call_cookie(
            &stale_cookie,
            "post",
            "/api/v1/admin/operator-tokens",
            Some(json!({ "name": "should-fail", "scopes": ["admin.read"] })),
        )
        .await;
    assert!(
        matches!(ms2, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "{ms2} {mv2}"
    );
}
