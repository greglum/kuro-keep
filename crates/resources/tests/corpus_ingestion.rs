#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Real-Postgres preflight, happy-path lifecycle, and concurrency tests for runtime pgvector
//! document ingestion. Safety edge cases live in `corpus_ingestion_safety.rs`.

mod common;

use axum::http::StatusCode;
use common::{env, key, unique};
use serde_json::{Value, json};

#[tokio::test]
async fn writer_validation_disguised_control_url_partial_privs_and_store_mismatch_refused() {
    let e = env(|_| {}).await;
    let reader = e.secret("vec-reader", Some("mw_vector_reader"));

    // 1. Control DB URL refused verbatim and under a disguised query string.
    let control_ref = format!("file:{}", e.dir.join("control-url").display());
    let mut disguised = e.base_url.clone();
    disguised.set_query(Some("application_name=disguised-writer"));
    let disguised_path = e.dir.join("control-disguised");
    std::fs::write(&disguised_path, disguised.as_str()).unwrap();
    let disguised_ref = format!("file:{}", disguised_path.display());

    for bad_ref in [&control_ref, &disguised_ref] {
        let (s, v) = e
            .call(
                "POST",
                "/api/v1/admin/resources",
                &[],
                json!({
                    "id": unique("vecbad"),
                    "kind": "vector",
                    "display_name": "Bad writer",
                    "config": {
                        "database_url": reader,
                        "writer_database_url": bad_ref,
                        "schema": "vec"
                    }
                }),
            )
            .await;
        assert_eq!(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected refusal for {bad_ref}: {v}"
        );
    }

    // 2. Store vector resources reject writer_database_url.
    let (s, v) = e
        .call(
            "POST",
            "/api/v1/admin/resources",
            &[],
            json!({
                "id": unique("vecst"),
                "kind": "vector",
                "display_name": "Store with writer",
                "config": {
                    "connection": "some-store",
                    "writer_database_url": reader,
                    "corpora": []
                }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");

    // 3. Role missing ONLY `SELECT` on `vec.chunks` fails preflight BEFORE spending tokens.
    let noselect_role = unique("mw_nosel_");
    let setup_noselect = format!(
        "DO $$ BEGIN
            CREATE ROLE {noselect_role} LOGIN NOINHERIT PASSWORD 'mw_test_reader';
            EXECUTE format('GRANT CONNECT ON DATABASE %I TO {noselect_role}', current_database());
            GRANT USAGE ON SCHEMA vec, public TO {noselect_role};
            GRANT SELECT, INSERT, UPDATE ON vec.corpora TO {noselect_role};
            GRANT SELECT, INSERT, UPDATE, DELETE ON vec.documents TO {noselect_role};
            GRANT INSERT, DELETE ON vec.chunks TO {noselect_role};
            GRANT SELECT, INSERT ON vec.ingest_receipts TO {noselect_role};
         END $$;"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(setup_noselect))
        .execute(e.db())
        .await
        .unwrap();
    let noselect_ref = e.secret("vec-noselect", Some(&noselect_role));

    // 4. Writer pointing to a different database fails store-identity parity BEFORE billing.
    let mut other_db_url = e.base_url.clone();
    other_db_url.set_username("mw_vector_writer").unwrap();
    other_db_url.set_password(Some("mw_test_reader")).unwrap();
    other_db_url.set_path("/postgres");
    let other_db_path = e.dir.join("vec-other-db");
    std::fs::write(&other_db_path, other_db_url.as_str()).unwrap();
    let other_db_ref = format!("file:{}", other_db_path.display());

    let model = unique("emb");
    e.create_resource(&model, "model", e.model_config(16)).await;

    for (label, writer_ref) in [
        ("readonly", &reader),
        ("missing_chunks_select", &noselect_ref),
        ("different_database", &other_db_ref),
    ] {
        let vec_id = unique("vecp");
        let (s, v) = e
            .call(
                "POST",
                "/api/v1/admin/resources",
                &[],
                json!({
                    "id": vec_id,
                    "kind": "vector",
                    "display_name": label,
                    "config": {
                        "database_url": reader,
                        "writer_database_url": writer_ref,
                        "schema": "vec"
                    }
                }),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{label}: {v}");
        assert_eq!(v["config"]["writer_database_url"]["set"], true);
        assert!(!v.to_string().contains("mw_test_reader"));

        let dispatched_before = e.rec.total();
        let (s, v) = e
            .call(
                "POST",
                &format!("/api/v1/admin/resources/{vec_id}/documents"),
                &[("idempotency-key", &key())],
                json!({
                    "app_id": e.app,
                    "corpus": unique("c-"),
                    "corpus_title": "Preflight Check",
                    "embedding_resource": model,
                    "document_id": "doc-1",
                    "title": "Check",
                    "source_ref": "docs/check.md",
                    "visibility": "corpus",
                    "content": "Must fail preflight before any embedding call."
                }),
            )
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{label}: {v}");
        assert_eq!(v["error"]["field"], "/writer_database_url", "{label}: {v}");
        assert_eq!(e.rec.total(), dispatched_before, "{label}: zero provider calls");
    }

    let cleanup = format!(
        "REVOKE ALL PRIVILEGES ON ALL TABLES IN SCHEMA vec FROM {noselect_role};
         REVOKE ALL PRIVILEGES ON SCHEMA vec, public FROM {noselect_role};
         DO $$ BEGIN EXECUTE format('REVOKE CONNECT ON DATABASE %I FROM {noselect_role}', current_database()); END $$;
         DROP ROLE {noselect_role};"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(cleanup))
        .execute(e.db())
        .await
        .unwrap();
}

#[tokio::test]
async fn runtime_ingest_lifecycle_search_and_concurrent_uploads() {
    let e = env(|_| {}).await;
    let (model, other_model, vec_res, corpus) = (unique("emb"), unique("emb2"), unique("vec"), unique("c-"));
    e.create_resource(&model, "model", e.model_config(16)).await;
    e.create_resource(&other_model, "model", e.model_config(16)).await;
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

    let ingest_path = format!("/api/v1/admin/resources/{vec_res}/documents");
    let doc_text = format!(
        "{}\n\n{}",
        "Northern plains trail map and seasonal shelter access. ".repeat(8),
        "Ranger station visitor hours and camp registration rules. ".repeat(8),
    );
    let body = json!({
        "app_id": e.app,
        "corpus": corpus,
        "corpus_title": "Runtime Handbook",
        "embedding_resource": model,
        "document_id": "guide-1",
        "title": "Trail Guide",
        "source_ref": "handbook/trail-guide.md",
        "visibility": "corpus",
        "content": doc_text,
        "chunk_chars": 240,
        "overlap_chars": 40
    });

    // Missing operator grants -> 403 before spending tokens.
    let before = e.rec.total();
    let (s, v) = e
        .call("POST", &ingest_path, &[("idempotency-key", &key())], body.clone())
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(e.rec.total(), before);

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

    // First ingest succeeds with dedicated least-privilege mw_vector_writer.
    let idem = key();
    let (s, v) = e
        .call("POST", &ingest_path, &[("idempotency-key", &idem)], body.clone())
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["ingest_state"], "committed");
    assert_eq!(v["usage"]["state"], "settled");

    // Same-key retry returns durable committed ingest outcome.
    let (s, dup) = e
        .call("POST", &ingest_path, &[("idempotency-key", &idem)], body)
        .await;
    assert_eq!(s, StatusCode::OK, "{dup}");
    assert_eq!(dup["duplicate"], true);
    assert_eq!(dup["ingest_state"], "committed");
    assert_eq!(dup["corpus"], corpus);
    assert_eq!(dup["document_id"], "guide-1");

    // Overlapping concurrent uploads to two different documents in the same corpus: zero deadlock.
    let (k_a, k_b) = (key(), key());
    let h_a = [("idempotency-key", k_a.as_str())];
    let h_b = [("idempotency-key", k_b.as_str())];
    let (res_a, res_b) = tokio::join!(
        e.call(
            "POST",
            &ingest_path,
            &h_a,
            json!({
                "app_id": e.app,
                "corpus": corpus,
                "document_id": "concurrent-a",
                "title": "Concurrent A",
                "source_ref": "handbook/a.md",
                "visibility": "corpus",
                "content": "Concurrent document alpha content."
            }),
        ),
        e.call(
            "POST",
            &ingest_path,
            &h_b,
            json!({
                "app_id": e.app,
                "corpus": corpus,
                "document_id": "concurrent-b",
                "title": "Concurrent B",
                "source_ref": "handbook/b.md",
                "visibility": "corpus",
                "content": "Concurrent document beta content."
            }),
        )
    );
    assert_eq!(res_a.0, StatusCode::OK, "concurrent-a: {}", res_a.1);
    assert_eq!(res_b.0, StatusCode::OK, "concurrent-b: {}", res_b.1);

    // Search sees ingested document once corpus grants are added.
    sqlx::query("INSERT INTO app_corpus_grants (app_id, resource_id, corpus) VALUES ($1, $2, $3)")
        .bind(&e.app)
        .bind(&vec_res)
        .bind(&corpus)
        .execute(e.db())
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_corpus_grants (principal_id, resource_id, corpus) VALUES ($1, $2, $3)")
        .bind(e.user)
        .bind(&vec_res)
        .bind(&corpus)
        .execute(e.db())
        .await
        .unwrap();
    let (s, found) = e
        .call(
            "POST",
            &format!("/_mw/api/v1/search/{vec_res}/query"),
            &[("idempotency-key", &key())],
            json!({ "corpus": corpus, "query": "northern plains trail map", "k": 5 }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{found}");
    assert!(
        found["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["source"]["document_id"] == "guide-1")
    );

    // Mismatched embedding_resource -> 409 Conflict with zero dispatches.
    let dispatched = e.rec.total();
    let (s, _) = e
        .call(
            "POST",
            &ingest_path,
            &[("idempotency-key", &key())],
            json!({
                "app_id": e.app,
                "corpus": corpus,
                "embedding_resource": other_model,
                "document_id": "guide-2",
                "title": "Mismatch",
                "source_ref": "handbook/m.md",
                "visibility": "corpus",
                "content": "Should fail."
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(e.rec.total(), dispatched);

    // Clean delete removes document, chunks, and grants; release exclusive ownership for shared test DB.
    let (s, _) = e
        .call(
            "DELETE",
            &format!("{ingest_path}/{corpus}/guide-1"),
            &[],
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    sqlx::query("DELETE FROM corpus_mutable_stores WHERE resource_id = $1")
        .bind(&vec_res)
        .execute(e.db())
        .await
        .unwrap();
}
