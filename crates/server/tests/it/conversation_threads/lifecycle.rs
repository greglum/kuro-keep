use axum::http::{Method, StatusCode};
use kernel::sha256_hex;
use serde_json::{Value, json};
use sqlx::types::Uuid;

use super::{idem_key, parse_sse_events, send_turn};
use crate::gp_support::{CSRF, Harness};

pub(super) async fn assert_thread_lifecycle(h: Harness, thread_id: String) {
    // 6. Active-turn lease blocks concurrent turns with 409 and charges zero paid operations.
    let paid_before: i64 = sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE app_id = $1")
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("paid count");
    sqlx::query(
        "UPDATE threads SET active_turn_id = $2, active_turn_expires_at = now() + interval '5 minutes' WHERE id = $1",
    )
    .bind(Uuid::parse_str(&thread_id).expect("uuid"))
    .bind(Uuid::new_v4())
    .execute(&h.db)
    .await
    .expect("set lease");
    let (s, conflict_raw) = send_turn(
        &h,
        &h.app_cookie,
        &thread_id,
        &idem_key("turn4-conflict00"),
        json!({
            "resource": h.model_id,
            "content": "Should conflict while busy",
            "max_tokens": 64
        }),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "busy thread must 409: {}",
        String::from_utf8_lossy(&conflict_raw)
    );
    let paid_after: i64 = sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE app_id = $1")
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("paid count after");
    assert_eq!(paid_after, paid_before, "409 must not spend budget");
    sqlx::query("UPDATE threads SET active_turn_id = NULL, active_turn_expires_at = NULL WHERE id = $1")
        .bind(Uuid::parse_str(&thread_id).expect("uuid"))
        .execute(&h.db)
        .await
        .expect("clear lease");

    // 7. Output-blocked turn emits content_filter, leaves messages unchanged, and releases lease.
    let (s, v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/guardrails",
            json!({
                "id": "block-out-word",
                "display_name": "Block Output",
                "app_id": h.app_id,
                "stage": "output",
                "action": "block",
                "priority": 5,
                "rules": [{ "kind": "regex", "name": "any-fixture", "pattern": "(?i)fixture|hello|answer|echo" }]
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "output block policy: {v}");
    let (s, raw_blk) = send_turn(
        &h,
        &h.app_cookie,
        &thread_id,
        &idem_key("turn5-blocked000"),
        json!({
            "resource": h.model_id,
            "content": "echo hello",
            "max_tokens": 64
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let evs_blk = parse_sse_events(&raw_blk);
    assert!(
        evs_blk
            .iter()
            .any(|(e, d)| e == "error" && d["code"] == "content_filter"),
        "expected content_filter SSE error, got {evs_blk:?}"
    );
    let (s, detail) = h
        .app_api(
            Method::GET,
            &format!("/_mw/api/v1/threads/{thread_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(detail["messages"].as_array().expect("messages").len(), 6);
    assert_eq!(detail["active_turn"], false);

    // 8. Cross-principal isolation: another user with app access gets 404 on user 1's thread.
    let other_id = Uuid::new_v4();
    let other_tok = format!("other-{}", Uuid::new_v4().simple());
    sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, 'http://localhost:9090', $2, false)")
        .bind(other_id)
        .bind(format!("sub-{other_id}"))
        .execute(&h.db)
        .await
        .expect("other principal");
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(other_id)
        .bind(&h.app_id)
        .execute(&h.db)
        .await
        .expect("other app access");
    sqlx::query("INSERT INTO sessions (id, token_hash, principal_id, kind, app_id, host, csrf_token, expires_at) VALUES ($1,$2,$3,'app',$4,$5,$6,now() + interval '1 hour')")
        .bind(Uuid::new_v4())
        .bind(sha256_hex(&other_tok))
        .bind(other_id)
        .bind(&h.app_id)
        .bind(&h.app_host)
        .bind(CSRF)
        .execute(&h.db)
        .await
        .expect("other sess");
    let other_cookie = format!("mw_session={other_tok}");
    let origin = format!("http://{}", h.app_host);
    for method in [Method::GET, Method::DELETE] {
        let (s, _) = h
            .send(h.req(
                method,
                &h.app_host,
                &format!("/_mw/api/v1/threads/{thread_id}"),
                &[
                    ("cookie", other_cookie.as_str()),
                    ("x-csrf-token", CSRF),
                    ("origin", origin.as_str()),
                ],
                None,
            ))
            .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    // 9. Opt-out increments threads_generation, blocks reads/writes, reports stored_thread_count,
    // and allows owner bulk self-deletion via DELETE /_mw/api/v1/threads without a thread UUID.
    let gen_before: i64 = sqlx::query_scalar("SELECT threads_generation FROM apps WHERE id = $1")
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("gen before");
    let (s, _) = h
        .admin(
            Method::PATCH,
            &format!("/api/v1/admin/apps/{}", h.app_id),
            json!({ "store_threads": false }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let gen_after: i64 = sqlx::query_scalar("SELECT threads_generation FROM apps WHERE id = $1")
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("gen after");
    assert_eq!(
        gen_after,
        gen_before + 1,
        "disabling store_threads must advance generation"
    );

    let (s, info) = h.app_api(Method::GET, "/_mw/api/v1/app", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(info["app"]["store_threads"], false);
    assert_eq!(info["stored_thread_count"], 1);

    let (s, _) = h
        .app_api(
            Method::GET,
            &format!("/_mw/api/v1/threads/{thread_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, del) = h
        .app_api(Method::DELETE, "/_mw/api/v1/threads", Value::Null)
        .await;
    assert_eq!(s, StatusCode::OK, "owner bulk self-delete must succeed: {del}");
    assert_eq!(del["deleted"], 1);
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM thread_messages WHERE thread_id = $1")
        .bind(Uuid::parse_str(&thread_id).expect("uuid"))
        .fetch_one(&h.db)
        .await
        .expect("remaining");
    assert_eq!(remaining, 0);

    // 10. Retention pruning deletes expired idle threads while preserving recent ones.
    let (s, _) = h
        .admin(
            Method::PATCH,
            &format!("/api/v1/admin/apps/{}", h.app_id),
            json!({ "store_threads": true }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, old_t) = h
        .app_api(
            Method::POST,
            "/_mw/api/v1/threads",
            json!({ "title": "Old thread" }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let old_id = Uuid::parse_str(old_t["id"].as_str().expect("old id")).expect("uuid");
    let (s, new_t) = h
        .app_api(
            Method::POST,
            "/_mw/api/v1/threads",
            json!({ "title": "Recent thread" }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let new_id = Uuid::parse_str(new_t["id"].as_str().expect("new id")).expect("uuid");

    sqlx::query("UPDATE threads SET updated_at = now() - interval '90 days' WHERE id = $1")
        .bind(old_id)
        .execute(&h.db)
        .await
        .expect("backdate thread");
    resources::prune(&h.kernel).await;

    let old_exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM threads WHERE id = $1)")
        .bind(old_id)
        .fetch_one(&h.db)
        .await
        .expect("old exists");
    let new_exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM threads WHERE id = $1)")
        .bind(new_id)
        .fetch_one(&h.db)
        .await
        .expect("new exists");
    assert!(!old_exists, "expired thread must be pruned");
    assert!(new_exists, "recent thread must be retained");
}
