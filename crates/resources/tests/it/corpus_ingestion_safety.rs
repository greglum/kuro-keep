//! Real-Postgres safety tests for runtime pgvector ingestion: monotonic document generation
//! superseding, idempotent receipt replay, exclusive mutable store ownership, and destination-bound
//! deletion tombstones.

use crate::common::{env, key, unique};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[tokio::test]
async fn ingestion_generation_superseding_receipt_replay_exclusive_ownership_and_tombstones() {
    let e = env(|_| {}).await;
    let (model, vec_res, vec_b, corpus) = (unique("emb"), unique("vec"), unique("vecb"), unique("c-"));
    e.create_resource(&model, "model", e.model_config(16)).await;
    e.budget(1_000_000, None, 10).await;

    let reader = e.secret("vec-reader", Some("mw_vector_reader"));
    let writer = e.secret("vec-writer", Some("mw_vector_writer"));
    e.create_resource(
        &vec_res,
        "vector",
        json!({
            "database_url": reader,
            "writer_database_url": writer,
            "schema": "vec"
        }),
    )
    .await;
    e.grant(&vec_res, "search.query").await;
    e.grant(&model, "model.embed").await;
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(e.operator)
        .bind(&e.app)
        .execute(e.db())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.embed')",
    )
    .bind(e.operator)
    .bind(&model)
    .execute(e.db())
    .await
    .unwrap();

    let ingest_path = format!("/api/v1/admin/resources/{vec_res}/documents");
    let idem_v1 = key();
    let v1_body = json!({
        "app_id": e.app,
        "corpus": corpus,
        "corpus_title": "Safety Corpus",
        "embedding_resource": model,
        "document_id": "guide-1",
        "title": "Trail Guide V1",
        "source_ref": "handbook/v1.md",
        "visibility": "corpus",
        "content": "Initial public trail guide."
    });
    let (s, v1) = e
        .call(
            "POST",
            &ingest_path,
            &[("idempotency-key", &idem_v1)],
            v1_body.clone(),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v1}");
    let req_v1: uuid::Uuid = v1["request_id"].as_str().unwrap().parse().unwrap();

    // Update guide-1 to restricted V2.
    let (s, v2) = e
        .call(
            "POST",
            &ingest_path,
            &[("idempotency-key", &key())],
            json!({
                "app_id": e.app,
                "corpus": corpus,
                "document_id": "guide-1",
                "title": "Trail Guide V2",
                "source_ref": "handbook/v2.md",
                "visibility": "restricted",
                "content": "Updated restricted guidance."
            }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v2}");

    // Case 1 (receipt present): V1 vector write already committed before control-DB failure.
    // Replaying V1 finishes bookkeeping (200) WITHOUT overwriting V2!
    sqlx::query(
        "UPDATE corpus_ingest_jobs SET state = 'embedded', pending_chunks = $2, pending_vectors = $3 WHERE request_id = $1",
    )
    .bind(req_v1)
    .bind(json!(["Stale V1"]))
    .bind(json!([vec![0.25f32; 16]]))
    .execute(e.db())
    .await
    .unwrap();
    let dispatched_before = e.rec.total();
    let (s, replayed) = e
        .call("POST", &ingest_path, &[("idempotency-key", &idem_v1)], v1_body)
        .await;
    assert_eq!(s, StatusCode::OK, "{replayed}");
    assert_eq!(replayed["resumed"], true);
    assert_eq!(e.rec.total(), dispatched_before);
    let (title_now, vis_now): (String, String) =
        sqlx::query_as("SELECT title, visibility FROM vec.documents WHERE corpus_id = $1 AND id = 'guide-1'")
            .bind(&corpus)
            .fetch_one(e.db())
            .await
            .unwrap();
    assert_eq!(
        (title_now.as_str(), vis_now.as_str()),
        ("Trail Guide V2", "restricted")
    );

    // Case 2 (NO receipt, superseded doc_generation): an older embedded job whose first vector
    // write never ran is refused with 409 Conflict after a newer update or deletion!
    let old_idem = key();
    let old_body = json!({
        "app_id": e.app,
        "corpus": corpus,
        "document_id": "superseded-doc",
        "title": "Old Public",
        "source_ref": "handbook/old.md",
        "visibility": "corpus",
        "content": "Old public text."
    });
    let (s, old_res) = e
        .call(
            "POST",
            &ingest_path,
            &[("idempotency-key", &old_idem)],
            old_body.clone(),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{old_res}");
    let old_req_id: uuid::Uuid = old_res["request_id"].as_str().unwrap().parse().unwrap();
    let (s, _) = e
        .call(
            "POST",
            &ingest_path,
            &[("idempotency-key", &key())],
            json!({
                "app_id": e.app,
                "corpus": corpus,
                "document_id": "superseded-doc",
                "title": "New Restricted",
                "source_ref": "handbook/new.md",
                "visibility": "restricted",
                "content": "Restricted replacement."
            }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    // Simulate that old_req_id never wrote to pgvector (no receipt) and remained 'embedded'.
    sqlx::query("DELETE FROM vec.ingest_receipts WHERE request_id = $1")
        .bind(old_req_id)
        .execute(e.db())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE corpus_ingest_jobs SET state = 'embedded', pending_chunks = $2, pending_vectors = $3 WHERE request_id = $1",
    )
    .bind(old_req_id)
    .bind(json!(["Old public text."]))
    .bind(json!([vec![0.25f32; 16]]))
    .execute(e.db())
    .await
    .unwrap();
    let (s, rejected) = e
        .call("POST", &ingest_path, &[("idempotency-key", &old_idem)], old_body)
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{rejected}");
    let (t_sup, v_sup): (String, String) = sqlx::query_as(
        "SELECT title, visibility FROM vec.documents WHERE corpus_id = $1 AND id = 'superseded-doc'",
    )
    .bind(&corpus)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!((t_sup.as_str(), v_sup.as_str()), ("New Restricted", "restricted"));

    // Case 2b (secret-ref swap to a different physical store under the same revision):
    // persisting store identity on corpus_ingest_jobs refuses commit with 409 Conflict BEFORE
    // touching pgvector if the verified destination differs from preflight.
    let swap_idem = key();
    let swap_body = json!({
        "app_id": e.app,
        "corpus": corpus,
        "document_id": "swap-doc",
        "title": "Swap Check",
        "source_ref": "handbook/swap.md",
        "visibility": "corpus",
        "content": "Store binding check."
    });
    let (s, swap_res) = e
        .call(
            "POST",
            &ingest_path,
            &[("idempotency-key", &swap_idem)],
            swap_body.clone(),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{swap_res}");
    let swap_req: uuid::Uuid = swap_res["request_id"].as_str().unwrap().parse().unwrap();
    sqlx::query("DELETE FROM vec.documents WHERE corpus_id = $1 AND id = 'swap-doc'")
        .bind(&corpus)
        .execute(e.db())
        .await
        .unwrap();
    sqlx::query("DELETE FROM vec.ingest_receipts WHERE request_id = $1")
        .bind(swap_req)
        .execute(e.db())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE corpus_ingest_jobs
            SET state = 'embedded', store_database = 'different_db',
                pending_chunks = $2, pending_vectors = $3
          WHERE request_id = $1",
    )
    .bind(swap_req)
    .bind(json!(["Store binding check."]))
    .bind(json!([vec![0.25f32; 16]]))
    .execute(e.db())
    .await
    .unwrap();
    sqlx::query("DELETE FROM corpus_mutable_stores WHERE resource_id = $1")
        .bind(&vec_res)
        .execute(e.db())
        .await
        .unwrap();
    let (s, swap_err) = e
        .call(
            "POST",
            &ingest_path,
            &[("idempotency-key", &swap_idem)],
            swap_body,
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{swap_err}");
    let swap_absent: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM vec.documents WHERE corpus_id = $1 AND id = 'swap-doc')",
    )
    .bind(&corpus)
    .fetch_one(e.db())
    .await
    .unwrap();
    let receipt_absent: bool =
        sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM vec.ingest_receipts WHERE request_id = $1)")
            .bind(swap_req)
            .fetch_one(e.db())
            .await
            .unwrap();
    let store_unclaimed: bool =
        sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM corpus_mutable_stores WHERE resource_id = $1)")
            .bind(&vec_res)
            .fetch_one(e.db())
            .await
            .unwrap();
    assert!(swap_absent, "mismatched store identity must never write vectors");
    assert!(
        receipt_absent,
        "mismatched store identity must not insert a receipt"
    );
    assert!(
        store_unclaimed,
        "rejected retry must not claim the new destination store"
    );

    // Re-claim mutable store via a valid new ingest on vec_res for the exclusive ownership check below.
    let (s, _) = e
        .call(
            "POST",
            &ingest_path,
            &[("idempotency-key", &key())],
            json!({
                "app_id": e.app,
                "corpus": corpus,
                "document_id": "owner-doc",
                "title": "Owner Doc",
                "source_ref": "handbook/owner.md",
                "visibility": "corpus",
                "content": "Establishes exclusive store ownership."
            }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    // Case 3 (exclusive mutable store ownership): a second resource B targeting the SAME store
    // and schema is refused on BOTH ingestion (409, zero embed calls) AND search (409).
    e.create_resource(
        &vec_b,
        "vector",
        json!({
            "database_url": reader,
            "writer_database_url": writer,
            "schema": "vec"
        }),
    )
    .await;
    e.grant(&vec_b, "search.query").await;
    sqlx::query("INSERT INTO app_corpus_grants (app_id, resource_id, corpus) VALUES ($1, $2, $3)")
        .bind(&e.app)
        .bind(&vec_b)
        .bind(&corpus)
        .execute(e.db())
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_corpus_grants (principal_id, resource_id, corpus) VALUES ($1, $2, $3)")
        .bind(e.user)
        .bind(&vec_b)
        .bind(&corpus)
        .execute(e.db())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO document_grants (principal_id, resource_id, corpus, document_id) VALUES ($1, $2, $3, 'superseded-doc')",
    )
    .bind(e.user)
    .bind(&vec_b)
    .bind(&corpus)
    .execute(e.db())
    .await
    .unwrap();
    let before_b = e.rec.total();
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{vec_b}/documents"),
            &[("idempotency-key", &key())],
            json!({
                "app_id": e.app,
                "corpus": corpus,
                "document_id": "doc-b",
                "title": "From B",
                "source_ref": "b.md",
                "visibility": "corpus",
                "content": "Must fail before billing."
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(e.rec.total(), before_b);
    let (s, _) = e
        .call(
            "POST",
            &format!("/_mw/api/v1/search/{vec_b}/query"),
            &[("idempotency-key", &key())],
            json!({ "corpus": corpus, "query": "restricted replacement", "k": 5 }),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    // App discovery on alias resource B must NOT disclose vec_res's corpus title ("Safety Corpus"):
    // it falls back to the granted corpus ID.
    let (s, app_info) = e.call("GET", "/_mw/api/v1/app", &[], Value::Null).await;
    assert_eq!(s, StatusCode::OK, "{app_info}");
    let b_entry = app_info["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == vec_b)
        .expect("vec_b in app resources");
    let b_corpus = b_entry["corpora"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == corpus)
        .expect("corpus on vec_b");
    assert_eq!(
        b_corpus["name"], corpus,
        "alias resource must fall back to corpus ID instead of leaking owner title: {b_corpus}"
    );

    // Case 4 (destination-bound delete tombstone + monotonic recovery revision).
    let (sys_id, db_name): (i64, String) = sqlx::query_as(
        "SELECT (SELECT system_identifier::bigint FROM pg_control_system()), current_database()",
    )
    .fetch_one(e.db())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO document_grants (principal_id, resource_id, corpus, document_id) VALUES ($1, $2, $3, 'guide-1')",
    )
    .bind(e.user)
    .bind(&vec_res)
    .bind(&corpus)
    .execute(e.db())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO corpus_document_deletions (
            resource_id, resource_revision, store_system_id, store_database, store_schema,
            corpus, document_id, grants_removed
         ) VALUES ($1, 1, $2, $3, 'other_schema', $4, 'guide-1', 0)",
    )
    .bind(&vec_res)
    .bind(sys_id)
    .bind(&db_name)
    .bind(&corpus)
    .execute(e.db())
    .await
    .unwrap();
    let (s, _) = e
        .call(
            "POST",
            "/api/v1/admin/corpus-grants",
            &[],
            json!({ "type": "document", "resource": vec_res, "corpus": corpus, "principal": e.user, "document": "guide-1" }),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let del_path = format!("{ingest_path}/{corpus}/guide-1");
    let (s, _) = e.call("DELETE", &del_path, &[], Value::Null).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let doc_still_there: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM vec.documents WHERE corpus_id = $1 AND id = 'guide-1')",
    )
    .bind(&corpus)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert!(doc_still_there);

    // Recovery revision 2 pointing back to matching store finishes cleanup cleanly even if vector row is gone.
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{vec_res}/revisions"),
            &[],
            json!({
                "config": {
                    "database_url": reader,
                    "writer_database_url": writer,
                    "schema": "vec"
                }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    sqlx::query(
        "UPDATE corpus_document_deletions SET store_schema = 'vec' WHERE resource_id = $1 AND corpus = $2 AND document_id = 'guide-1'",
    )
    .bind(&vec_res)
    .bind(&corpus)
    .execute(e.db())
    .await
    .unwrap();
    sqlx::query("DELETE FROM vec.documents WHERE corpus_id = $1 AND id = 'guide-1'")
        .bind(&corpus)
        .execute(e.db())
        .await
        .unwrap();
    let (s, del) = e.call("DELETE", &del_path, &[], Value::Null).await;
    assert_eq!(s, StatusCode::OK, "{del}");
    assert_eq!(del["grants_removed"], 1);
    let (s, _) = e.call("DELETE", &del_path, &[], Value::Null).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Case 5: deletion committing while upload awaits lock_document fails job admission (409).
    let doc = |t: &str, c: &str| json!({"app_id": e.app, "corpus": corpus, "document_id": "guide-race", "title": t, "source_ref": "r.md", "visibility": "corpus", "content": c});
    let (s, b) = e
        .call(
            "POST",
            &ingest_path,
            &[("idempotency-key", &key())],
            doc("R1", "Init."),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let disp0 = e.rec.total();
    let state_sql = "SELECT COALESCE((SELECT generation FROM corpus_document_generations WHERE (resource_id, corpus, document_id) = ($1, $2, 'guide-race')), 0), (SELECT count(*) FROM corpus_ingest_jobs WHERE (resource_id, corpus, document_id) = ($1, $2, 'guide-race')), count(*) FILTER (WHERE state = 'released_no_charge'), count(*) FILTER (WHERE state = 'reserved') FROM paid_operations WHERE app_id = $3 AND resource_id = $4";
    let (_, j0, rel0, _): (i64, i64, i64, i64) = sqlx::query_as(state_sql)
        .bind(&vec_res)
        .bind(&corpus)
        .bind(&e.app)
        .bind(&model)
        .fetch_one(e.db())
        .await
        .unwrap();
    let mut del_tx = e.db().begin().await.unwrap();
    let (pid, del_gen): (i32, i64) = sqlx::query_as(
        "WITH l AS (SELECT pg_advisory_xact_lock(hashtextextended(format('doc:%s:%s:%s', $1, $2, 'guide-race'), 0))), g AS (INSERT INTO corpus_document_generations (resource_id, corpus, document_id, generation) VALUES ($1, $2, 'guide-race', 1) ON CONFLICT (resource_id, corpus, document_id) DO UPDATE SET generation = corpus_document_generations.generation + 1 RETURNING generation), d AS (INSERT INTO corpus_document_deletions (resource_id, resource_revision, store_system_id, store_database, store_schema, corpus, document_id, grants_removed) VALUES ($1, 2, $3, $4, 'vec', $2, 'guide-race', 0) RETURNING 1) SELECT pg_backend_pid(), g.generation FROM l, g, d",
    ).bind(&vec_res).bind(&corpus).bind(sys_id).bind(&db_name).fetch_one(&mut *del_tx).await.unwrap();
    let (done, rk) = (AtomicBool::new(false), key());
    let up = async {
        let h = [("idempotency-key", rk.as_str())];
        let r = e.call("POST", &ingest_path, &h, doc("R2", "Late.")).await;
        done.store(true, Ordering::Release);
        r
    };
    let wait = async {
        let mut b = false;
        for _ in 0..500 {
            if done.load(Ordering::Acquire) {
                break;
            }
            b = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))")
                .bind(pid).fetch_one(e.db()).await.unwrap();
            if b {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        del_tx.commit().await.unwrap();
        b
    };
    let ((rs, rb), blocked) = tokio::join!(up, wait);
    assert!(blocked, "upload never blocked on lock_document");
    assert_eq!(rs, StatusCode::CONFLICT, "{rb}");
    assert_eq!(e.rec.total(), disp0);
    let post: (i64, i64, i64, i64) = sqlx::query_as(state_sql)
        .bind(&vec_res)
        .bind(&corpus)
        .bind(&e.app)
        .bind(&model)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!(post, (del_gen, j0, rel0 + 1, 0));
    let race_del = format!("{ingest_path}/{corpus}/guide-race");
    let (s, d) = e.call("DELETE", &race_del, &[], Value::Null).await;
    assert_eq!(s, StatusCode::OK, "{d}");
    let gone: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM vec.documents WHERE corpus_id = $1 AND id = 'guide-race')",
    )
    .bind(&corpus)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert!(!gone);

    // Release exclusive mutable store ownership so other tests sharing `vec` remain isolated.
    sqlx::query("DELETE FROM corpus_mutable_stores WHERE resource_id = $1")
        .bind(&vec_res)
        .execute(e.db())
        .await
        .unwrap();
}
