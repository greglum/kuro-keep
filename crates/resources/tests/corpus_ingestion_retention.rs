#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Real-Postgres test of the retention sweep over interrupted document ingestion jobs.

mod common;

use axum::http::StatusCode;
use common::{env, key, unique};
use serde_json::json;
use uuid::Uuid;

/// Retention clears the text of a `pending` job once its key record is gone, its billing is closed
/// and no owner can still be running. Billing is untouched, and a late completion or an operator
/// reconcile of a cleared job stores nothing.
#[tokio::test]
async fn retention_clears_expired_pending_text_and_late_work_fails_safely() {
    // The model deadline outlives the test; the two waits below are 240 s and 185 s.
    let e = env(|l| {
        l.request_timeout_secs = 120;
        l.model_timeout_secs = 60;
    })
    .await;
    let l = &e.kernel.config.limits;
    let window = (l.request_timeout_secs + l.model_timeout_secs + 60) as f64;
    let (model, vec_res, corpus) = (unique("emb"), unique("vec"), unique("c-"));
    e.create_resource(&model, "model", e.model_config(16)).await;
    e.budget(1_000_000, None, 10).await;
    let reader = e.secret("vec-reader", Some("mw_vector_reader"));
    let writer = e.secret("vec-writer", Some("mw_vector_writer"));
    let cfg = json!({ "database_url": reader, "writer_database_url": writer, "schema": "vec" });
    e.create_resource(&vec_res, "vector", cfg).await;
    e.grant(&model, "model.embed").await;
    sqlx::query(
        "WITH a AS (INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2))
         INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $3, 'model.embed')",
    )
    .bind(e.operator)
    .bind(&e.app)
    .bind(&model)
    .execute(e.db())
    .await
    .unwrap();

    let path = format!("/api/v1/admin/resources/{vec_res}/documents");
    // Two uploads the provider holds: once released, it answers the first and fails the second.
    let (idem_ok, idem_fail) = (key(), key());
    let (head_ok, head_fail) = (
        [("idempotency-key", idem_ok.as_str())],
        [("idempotency-key", idem_fail.as_str())],
    );
    let body = |document: &str, content: &str| {
        json!({
            "app_id": e.app, "corpus": corpus, "corpus_title": "Late", "embedding_resource": model,
            "document_id": document, "title": "Late", "source_ref": "late.md", "visibility": "corpus",
            "content": content
        })
    };
    let answered = e.call("POST", &path, &head_ok, body("late", "[[hang]]"));
    let failed = e.call("POST", &path, &head_fail, body("late-fail", "[[hang]] [[fail]]"));
    let before = e.rec.total();
    let job = async |id: Uuid| -> (String, bool, String, String) {
        sqlx::query_as(
            "SELECT j.state, j.pending_chunks IS NOT NULL, COALESCE(j.error_code, ''), o.state
               FROM corpus_ingest_jobs j JOIN paid_operations o USING (request_id) WHERE request_id = $1",
        )
        .bind(id)
        .fetch_one(e.db())
        .await
        .unwrap()
    };
    let kept = |billing: &str| ("pending".to_owned(), true, String::new(), billing.to_owned());
    let cleared = |billing: &str| {
        (
            "failed".to_owned(),
            false,
            "expired".to_owned(),
            billing.to_owned(),
        )
    };
    let sweeps = async {
        let mut tries = 0;
        while e.rec.total() < before + 2 {
            tries += 1;
            assert!(tries <= 500, "both uploads must reach the provider");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let held: Vec<Uuid> = sqlx::query_scalar(
            "SELECT request_id FROM corpus_ingest_jobs WHERE resource_id = $1 ORDER BY document_id",
        )
        .bind(&vec_res)
        .fetch_all(e.db())
        .await
        .unwrap();
        let [live, live_fail] = held[..] else {
            panic!("two held jobs: {held:?}")
        };
        // Billing state, job age, whether the key record remains, and whether the text is cleared.
        // 30 s either side of the window, so a slow run cannot move a row across it.
        let (old, young) = (window + 30.0, window - 30.0);
        let cases = [
            ("unresolved", old, false, true),
            ("settled", old, false, true),
            ("released_no_charge", old, false, true),
            ("unresolved", old, true, false),
            ("unresolved", young, false, false),
            ("reserved", old, false, false),
        ];
        let mut jobs = Vec::new();
        for (billing, age, keyed, clears) in cases {
            let id = Uuid::now_v7();
            for sql in [
                "INSERT INTO resource_requests SELECT (jsonb_populate_record(r, jsonb_build_object('id', $1::uuid))).*
                   FROM resource_requests r WHERE id = $2 AND $3 <> '' AND $4 > 0",
                "INSERT INTO paid_operations SELECT (jsonb_populate_record(o, jsonb_build_object('request_id', $1::uuid,
                        'state', $3::text, 'reserved_at', now(), 'finished_at', now()))).*
                   FROM paid_operations o WHERE request_id = $2 AND $4 > 0",
                "INSERT INTO corpus_ingest_jobs SELECT (jsonb_populate_record(j, jsonb_build_object('request_id', $1::uuid,
                        'updated_at', now() - make_interval(secs => $4)))).*
                   FROM corpus_ingest_jobs j WHERE request_id = $2 AND $3 <> ''",
            ] {
                let q = sqlx::query(sql).bind(id).bind(live).bind(billing).bind(age);
                assert_eq!(q.execute(e.db()).await.unwrap().rows_affected(), 1);
            }
            if keyed {
                sqlx::query(
                    "INSERT INTO idempotency_keys (app_id, principal_id, key_hash, request_hash, request_id, expires_at)
                     SELECT app_id, principal_id, $1::text, request_hash, $1, now() FROM idempotency_keys
                      WHERE request_id = $2",
                )
                .bind(id)
                .bind(live)
                .execute(e.db())
                .await
                .unwrap();
            }
            jobs.push((id, billing, clears));
        }
        // The dispatched jobs with running owners are past every wait too: only billing keeps them.
        for sql in [
            "DELETE FROM idempotency_keys WHERE request_id = $1",
            "UPDATE corpus_ingest_jobs SET updated_at = now() - interval '1 day' WHERE request_id = $1",
        ] {
            for id in [live, live_fail] {
                sqlx::query(sql).bind(id).execute(e.db()).await.unwrap();
            }
        }
        resources::prune(&e.kernel).await;
        for id in [live, live_fail] {
            assert_eq!(job(id).await, kept("dispatched"));
        }
        for (id, billing, clears) in &jobs {
            let want = if *clears { cleared(billing) } else { kept(billing) };
            assert_eq!(job(*id).await, want, "{billing}");
        }

        // An operator can still reconcile a cleared job's billing.
        let expired = jobs[0].0;
        let url = format!("/api/v1/admin/operations/{expired}/reconcile");
        let body = json!({ "to": "released_no_charge", "reason": "no request at the provider" });
        let (s, v) = e.call("POST", &url, &[], body).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(job(expired).await, cleared("released_no_charge"));

        // The live jobs' billing closes under their owners and their text goes. The provider then
        // answers.
        sqlx::query(
            "UPDATE paid_operations SET state = 'unresolved', finished_at = now() WHERE request_id IN ($1, $2)",
        )
        .bind(live)
        .bind(live_fail)
        .execute(e.db())
        .await
        .unwrap();
        resources::prune(&e.kernel).await;
        for id in [live, live_fail] {
            assert_eq!(job(id).await, cleared("unresolved"));
        }
        e.rec.release_hung();
        (live, live_fail)
    };
    let (answered, failed, (live, live_fail)) = tokio::join!(answered, failed, sweeps);
    assert_eq!(job(live).await, cleared("settled"), "reported usage settles");
    for (label, (s, v)) in [("answered", answered), ("failed", failed)] {
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{label}: {v}");
        let message = v["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("expired before embedding finished"),
            "{label}: {v}"
        );
    }
    assert_eq!(job(live_fail).await, cleared("unresolved"));
    let outcomes: Vec<String> =
        sqlx::query_scalar("SELECT outcome FROM resource_requests WHERE id IN ($1, $2)")
            .bind(live)
            .bind(live_fail)
            .fetch_all(e.db())
            .await
            .unwrap();
    assert_eq!(outcomes, ["unavailable"; 2]);
    assert_eq!(e.rec.total(), before + 2, "nothing is sent again");
    let stored: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM vec.documents WHERE corpus_id = $1)
              + (SELECT count(*) FROM vec.ingest_receipts WHERE request_id IN ($2, $3))
              + (SELECT count(*) FROM corpus_ingest_jobs WHERE request_id IN ($2, $3) AND pending_vectors IS NOT NULL)",
    )
    .bind(&corpus)
    .bind(live)
    .bind(live_fail)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(stored, 0, "no document, receipt or vectors");
    sqlx::query("DELETE FROM corpus_mutable_stores WHERE resource_id = $1")
        .bind(&vec_res)
        .execute(e.db())
        .await
        .unwrap();
}
