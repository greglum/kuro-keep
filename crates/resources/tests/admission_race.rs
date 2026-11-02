#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! A connection an operator changes while a paid call sits between its provider route and its
//! admission transaction refuses the call with `conflict`; nothing is reserved. The unit test
//! `paid::tests` covers the same check for a new model revision.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{Env, env, unique};
use serde_json::{Value, json};

/// Embed on `res` while the admission transaction's request row waits on a table lock (the route
/// has already run by then), apply `change` to the connection, then let the call go on.
async fn embed_across(e: &Env, res: &str, change: &'static str, id: &str) -> (StatusCode, Value) {
    let mut lock = e.db().begin().await.unwrap();
    sqlx::query("LOCK TABLE resource_requests IN EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let edit = async {
        let waiting = "SELECT count(*) FROM pg_locks
                        WHERE NOT granted AND relation = 'resource_requests'::regclass
                          AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";
        for _ in 0..500 {
            let n: i64 = sqlx::query_scalar(waiting).fetch_one(e.db()).await.unwrap();
            if n > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        sqlx::query(change).bind(id).execute(e.db()).await.unwrap();
        lock.commit().await.unwrap();
    };
    let (answer, ()) = tokio::join!(e.embed(res, &["hello"]), edit);
    answer
}

#[tokio::test]
async fn a_connection_changed_during_admission_refuses_the_call() {
    let e = env(|_| {}).await;
    // An allowance, so a call the check let through would reserve.
    e.budget(1_000_000, None, 3).await;
    for change in [
        "UPDATE connections SET enabled = false WHERE id = $1",
        "UPDATE connections SET base_url = 'http://127.0.0.2:9/v1' WHERE id = $1",
    ] {
        let id = unique("race-");
        // Keyless and private, so nothing is ever sent: the call stops at admission.
        let connection = json!({ "id": id, "display_name": "LAN", "protocol": "openai_compatible",
                                 "preset": "vllm", "base_url": "http://127.0.0.1:9/v1",
                                 "allow_private_network": true });
        let model = json!({ "embed": { "model": "e", "version": "1", "dimensions": 8 },
                            "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 0 } });
        let res = e.connected_model(connection, model).await;
        let (s, v) = embed_across(&e, &res, change, &id).await;
        assert_eq!(s, StatusCode::CONFLICT, "{change}: {v}");
        assert_eq!(v["error"]["code"], "conflict", "{v}");
        let reserved: i64 = sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE resource_id = $1")
            .bind(&res)
            .fetch_one(e.db())
            .await
            .unwrap();
        assert_eq!(reserved, 0, "{change}: nothing reserved");
    }
}
