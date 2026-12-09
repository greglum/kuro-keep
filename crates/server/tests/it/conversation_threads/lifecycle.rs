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

    // 11. Composite (updated_at, id) cursor stays stable across renames and deletions, preserves
    //     legacy UUID cursors, and rejects malformed cursors with 422.
    let (s, _) = h
        .app_api(
            Method::DELETE,
            &format!("/_mw/api/v1/threads/{new_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    let mut ids = Vec::new();
    for (title, secs) in [
        ("Page thread 1", 30.0_f64),
        ("Page thread 2", 20.0_f64),
        ("Page thread 3", 10.0_f64),
    ] {
        let (s, created) = h
            .app_api(Method::POST, "/_mw/api/v1/threads", json!({ "title": title }))
            .await;
        assert_eq!(s, StatusCode::CREATED);
        let id = created["id"].as_str().expect("id").to_owned();
        let uuid = Uuid::parse_str(&id).expect("uuid");
        sqlx::query("UPDATE threads SET updated_at = now() - make_interval(secs => $2) WHERE id = $1")
            .bind(uuid)
            .bind(secs)
            .execute(&h.db)
            .await
            .expect("backdate paged thread");
        ids.push(id);
    }
    let (t1, t2, t3) = (&ids[0], &ids[1], &ids[2]);

    let (s, page1) = h
        .app_api(Method::GET, "/_mw/api/v1/threads?limit=2", Value::Null)
        .await;
    assert_eq!(s, StatusCode::OK);
    let page1_ids: Vec<&str> = page1["items"]
        .as_array()
        .expect("page1 items")
        .iter()
        .map(|v| v["id"].as_str().expect("id"))
        .collect();
    assert_eq!(page1_ids, vec![t3.as_str(), t2.as_str()]);
    let cursor = page1["next_cursor"].as_str().expect("composite next_cursor");
    assert!(cursor.contains('_'), "expected composite cursor, got {cursor}");

    // Renaming T2 advances T2.updated_at; the saved cursor still returns only [T1].
    let (s, _) = h
        .app_api(
            Method::PATCH,
            &format!("/_mw/api/v1/threads/{t2}"),
            json!({ "title": "Renamed thread 2" }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let page2_path = format!("/_mw/api/v1/threads?limit=2&cursor={cursor}");
    let (s, page2_renamed) = h.app_api(Method::GET, &page2_path, Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    let renamed_ids: Vec<&str> = page2_renamed["items"]
        .as_array()
        .expect("page2 renamed items")
        .iter()
        .map(|v| v["id"].as_str().expect("id"))
        .collect();
    assert_eq!(renamed_ids, vec![t1.as_str()]);
    assert!(page2_renamed["next_cursor"].is_null());

    // Deleting the boundary row T2 still leaves the cursor valid for [T1].
    let (s, _) = h
        .app_api(Method::DELETE, &format!("/_mw/api/v1/threads/{t2}"), Value::Null)
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, page2_deleted) = h.app_api(Method::GET, &page2_path, Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    let deleted_ids: Vec<&str> = page2_deleted["items"]
        .as_array()
        .expect("page2 deleted items")
        .iter()
        .map(|v| v["id"].as_str().expect("id"))
        .collect();
    assert_eq!(deleted_ids, vec![t1.as_str()]);
    assert!(page2_deleted["next_cursor"].is_null());

    // Legacy UUID cursor still works for an existing row and returns empty for a deleted row.
    let (s, legacy) = h
        .app_api(
            Method::GET,
            &format!("/_mw/api/v1/threads?limit=2&cursor={t3}"),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let legacy_ids: Vec<&str> = legacy["items"]
        .as_array()
        .expect("legacy items")
        .iter()
        .map(|v| v["id"].as_str().expect("id"))
        .collect();
    assert_eq!(legacy_ids, vec![t1.as_str()]);

    let (s, legacy_deleted) = h
        .app_api(
            Method::GET,
            &format!("/_mw/api/v1/threads?limit=2&cursor={t2}"),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(legacy_deleted["items"].as_array().expect("empty").len(), 0);
    assert!(legacy_deleted["next_cursor"].is_null());

    for bad in ["not-a-cursor", ""] {
        let (s, err) = h
            .app_api(
                Method::GET,
                &format!("/_mw/api/v1/threads?cursor={bad}"),
                Value::Null,
            )
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {err}");
        assert_eq!(err["error"]["code"], "validation_failed", "{bad}");
    }
}
