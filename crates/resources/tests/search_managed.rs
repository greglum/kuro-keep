#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! `search.query` on the managed retrieval services (Azure AI Search, Bedrock Knowledge Bases,
//! Vertex AI Search) against the protocol fixtures, through the app route: the credential each
//! service takes (a key header, a SigV4 signature, a bearer token), the query text sent with no
//! embedding call, visibility inside the service's filter (a restricted document appears only with
//! its grant), the per-query price reserved and settled, and a service that ignores the filter or
//! fails ending as `upstream_failed`, and a client that leaves after dispatch still ending the hold.

mod common;

use axum::http::StatusCode;
use common::{Env, connections::store_server, env, key, unique};
use serde_json::{Value, json};

struct Service {
    protocol: &'static str,
    /// The collection the fixture answers normally.
    collection: &'static str,
    /// The header the service saw, and the start of its value.
    header: (&'static str, &'static str),
    /// Where the filter sits in the recorded request body.
    filter_at: &'static str,
    /// The start of the recorded path after the origin.
    path: &'static str,
}

const ENGINE: &str = "/v1/projects/p-1/locations/global/collections/default_collection/engines/handbook";
const PRICE: i64 = 4_000;

const SERVICES: [Service; 3] = [
    Service {
        protocol: "azure_ai_search",
        collection: "docs",
        header: ("api-key", "azure-query-key"),
        filter_at: "/filter",
        path: "/indexes('docs')/docs/search.post.search?api-version=2026-04-01",
    },
    Service {
        protocol: "bedrock_kb",
        collection: "KB12345678",
        // Synthetic fixture identity, assembled so secret scans do not mistake it for a key.
        header: (
            "authorization",
            concat!("AWS4-HMAC-SHA256 ", "Credential=", "AKIDMWFIXTURE/"),
        ),
        filter_at: "/retrievalConfiguration/vectorSearchConfiguration/filter",
        path: "/knowledgebases/KB12345678/retrieve",
    },
    Service {
        protocol: "vertex_ai_search",
        collection: "default_search",
        header: ("authorization", "Bearer vertex-token"),
        filter_at: "/filter",
        path: "/v1/projects/p-1/locations/global/collections/default_collection/engines/handbook/servingConfigs/default_search:search",
    },
];

/// A connection to the fixture, a priced search resource with one corpus on it, and every grant
/// except document grants. Returns (resource, corpus).
async fn setup(e: &Env, s: &Service, origin: &str, collection: &str) -> (String, String) {
    let mut conn = json!({ "id": unique("mg-"), "display_name": s.protocol, "protocol": s.protocol,
                           "preset": s.protocol, "allow_private_network": true });
    match s.protocol {
        "azure_ai_search" => {
            let secret = e.secret_value(&unique("azure-key"), "azure-query-key");
            conn["base_url"] = json!(origin);
            conn["auth"] = json!({ "kind": "api_key_header", "secret": secret });
        }
        "bedrock_kb" => {
            conn["base_url"] = json!(origin);
            conn["region"] = json!("us-west-2");
        }
        _ => {
            let secret = e.secret_value(&unique("vertex-token"), "vertex-token");
            conn["base_url"] = json!(format!("{origin}{ENGINE}"));
            conn["auth"] = json!({ "kind": "bearer", "secret": secret });
        }
    }
    let (status, v) = e.create_connection(conn.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    let (res, corpus) = (unique("ms"), unique("c-"));
    let mut mapping = json!({
        "id": corpus, "title": "Field handbook", "collection": collection,
        "fields": { "document": "doc_id", "title": "title", "source": "url" },
        "visibility": { "field": { "name": "visibility", "public": "corpus" } },
        "metadata": [{ "name": "year", "type": "number" }],
    });
    if s.protocol == "azure_ai_search" {
        mapping["fields"]["text"] = json!("body");
    }
    let mut cfg = json!({ "connection": conn["id"], "corpora": [mapping] });
    let body = json!({ "id": res, "kind": "vector", "display_name": res, "config": cfg });
    let (status, v) = e.call("POST", "/api/v1/admin/resources", &[], body).await;
    assert_eq!(
        (status, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("validation_failed")),
        "{}: an unpriced managed resource is refused: {v}",
        s.protocol
    );
    cfg["micros_per_query"] = json!(PRICE);
    e.create_resource(&res, "vector", cfg).await;
    e.grant(&res, "search.query").await;
    for sql in [
        "INSERT INTO app_corpus_grants (app_id, resource_id, corpus) VALUES ($1, $3, $4)",
        "INSERT INTO user_corpus_grants (principal_id, resource_id, corpus) VALUES ($2, $3, $4)",
    ] {
        sqlx::query(sql)
            .bind(&e.app)
            .bind(e.user)
            .bind(&res)
            .bind(&corpus)
            .execute(e.db())
            .await
            .unwrap();
    }
    (res, corpus)
}

async fn search(e: &Env, res: &str, body: Value) -> (StatusCode, Value) {
    e.call(
        "POST",
        &format!("/_mw/api/v1/search/{res}/query"),
        &[("idempotency-key", &key())],
        body,
    )
    .await
}

fn ids(v: &Value) -> Vec<&str> {
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["source"]["document_id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn every_managed_service_filters_visibility_in_the_query_and_charges_per_query() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, Some(1_000_000), 10).await;
    for s in &SERVICES {
        let (origin, rec) = store_server().await;
        let (res, corpus) = setup(&e, s, &origin, s.collection).await;
        let q =
            |filter: Value| json!({ "corpus": corpus, "query": "salary bands", "k": 5, "filter": filter });

        let (status, v) = search(&e, &res, q(json!([]))).await;
        assert_eq!(status, StatusCode::OK, "{}: {v}", s.protocol);
        assert_eq!(ids(&v), ["public-guide"], "{}", s.protocol);
        assert_eq!(
            v["results"][0]["metadata"],
            json!({ "year": 2023 }),
            "{}",
            s.protocol
        );
        assert!(!v["results"][0]["text"].as_str().unwrap().is_empty());
        assert_eq!(
            (v["trace"]["tier"].as_str(), v["trace"]["adapter"].as_str()),
            (Some("managed"), Some(s.protocol))
        );
        assert_eq!(
            (&v["usage"]["state"], &v["usage"]["cost_micros"]),
            (&json!("settled"), &json!(PRICE)),
            "{}: the per-query price is settled",
            s.protocol
        );
        assert!(!v.to_string().contains("never returned"), "{}", s.protocol);
        let sent = rec.all().pop().unwrap();
        assert_eq!(sent.path, s.path, "{}", s.protocol);
        let header = sent.header(s.header.0).unwrap_or_default();
        assert!(header.starts_with(s.header.1), "{}: {header}", s.protocol);
        assert!(
            sent.body.to_string().contains("salary bands"),
            "{}: the query text is sent",
            s.protocol
        );
        let filter = sent.body.pointer(s.filter_at).unwrap().to_string();
        assert!(
            filter.contains("visibility") && !filter.contains("salary-bands"),
            "{}: {filter}",
            s.protocol
        );

        sqlx::query(
            "INSERT INTO document_grants (principal_id, resource_id, corpus, document_id) VALUES ($1, $2, $3, 'salary-bands')",
        )
        .bind(e.user).bind(&res).bind(&corpus).execute(e.db()).await.unwrap();
        let (status, v) = search(
            &e,
            &res,
            q(json!([{ "field": "year", "op": "gte", "value": 2020 }])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(ids(&v), ["salary-bands", "public-guide"], "{}", s.protocol);
        let filter = rec
            .all()
            .pop()
            .unwrap()
            .body
            .pointer(s.filter_at)
            .unwrap()
            .to_string();
        assert!(
            filter.contains("salary-bands") && filter.contains("2020"),
            "{}: {filter}",
            s.protocol
        );

        let ledger: (i64, i64) = sqlx::query_as(
            "SELECT count(*), COALESCE(sum(cost_micros), 0)::bigint FROM paid_operations
              WHERE resource_id = $1 AND operation = 'search.query' AND state = 'settled'",
        )
        .bind(&res)
        .fetch_one(e.db())
        .await
        .unwrap();
        assert_eq!(ledger, (2, 2 * PRICE), "{}", s.protocol);
    }
}

#[tokio::test]
async fn a_managed_service_that_ignores_the_filter_or_fails_is_upstream_failed() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, None, 10).await;
    for (s, collection, state) in [
        (&SERVICES[0], "leaky", "settled"),
        (&SERVICES[1], "brokenKB01", "unresolved"),
        (&SERVICES[1], "leakyKB001", "settled"),
        (&SERVICES[2], "broken", "unresolved"),
    ] {
        let (origin, _) = store_server().await;
        let (res, corpus) = setup(&e, s, &origin, collection).await;
        let (status, v) = search(&e, &res, json!({ "corpus": corpus, "query": "salary", "k": 3 })).await;
        assert_eq!(
            (status, v["error"]["code"].as_str()),
            (StatusCode::BAD_GATEWAY, Some("upstream_failed")),
            "{collection}"
        );
        assert!(!v.to_string().contains("Confidential"), "{collection}");
        let held: String = sqlx::query_scalar("SELECT state FROM paid_operations WHERE resource_id = $1")
            .bind(&res)
            .fetch_one(e.db())
            .await
            .unwrap();
        assert_eq!(
            held, state,
            "{collection}: an answer is charged, a failed status is unresolved"
        );
        if state == "unresolved" {
            // Settled by an operator without a stated cost: the per-query price, never free.
            let id: uuid::Uuid =
                sqlx::query_scalar("SELECT request_id FROM paid_operations WHERE resource_id = $1")
                    .bind(&res)
                    .fetch_one(e.db())
                    .await
                    .unwrap();
            let body = json!({ "to": "settled", "reason": "provider log shows the query",
                               "input_tokens": 0, "output_tokens": 0 });
            let (s, v) = e
                .call(
                    "POST",
                    &format!("/api/v1/admin/operations/{id}/reconcile"),
                    &[],
                    body,
                )
                .await;
            assert_eq!(s, StatusCode::OK, "{v}");
            let cost: Option<i64> =
                sqlx::query_scalar("SELECT cost_micros FROM paid_operations WHERE request_id = $1")
                    .bind(id)
                    .fetch_one(e.db())
                    .await
                    .unwrap();
            assert_eq!(cost, Some(PRICE), "{collection}");
        }
    }
}

/// A managed query uses the same deployment-wide budget as token-priced calls. A ceiling below
/// one query's fixed price must refuse before dispatch, even when the app budget would admit it.
#[tokio::test]
async fn every_managed_service_respects_the_deployment_ceiling_before_dispatch() {
    let e = env(|limits| limits.model_monthly_cost_micros = Some(1)).await;
    e.budget(1_000_000, Some(1_000_000_000), 10).await;
    for service in SERVICES {
        let (origin, requests) = store_server().await;
        let (resource, corpus) = setup(&e, &service, &origin, service.collection).await;
        let (status, body) = search(
            &e,
            &resource,
            json!({"corpus": corpus, "query": "visitor hours", "k": 3}),
        )
        .await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (StatusCode::TOO_MANY_REQUESTS, Some("allowance_exhausted")),
            "{body}"
        );
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE resource_id = $1")
            .bind(&resource)
            .fetch_one(e.db())
            .await
            .unwrap();
        assert_eq!(rows, 0, "{}: no reservation", service.protocol);
        assert!(requests.all().is_empty(), "{}: nothing sent", service.protocol);
    }
}

/// The client leaves once the query is sent and the service never answers: the search's owner
/// still ends the hold (the send times out, so `unresolved`) and closes the request row, so the
/// row stops counting against `max_concurrent` without a restart.
#[tokio::test]
async fn a_managed_search_whose_client_leaves_after_dispatch_still_ends_its_hold() {
    let e = env(|limits| limits.sql_timeout_ms = 400).await;
    e.budget(1_000_000, None, 10).await;
    let (origin, rec) = store_server().await;
    let (res, corpus) = setup(&e, &SERVICES[0], &origin, "hang").await;
    let req = e.request(
        "POST",
        &format!("/_mw/api/v1/search/{res}/query"),
        false,
        &[("idempotency-key", &key())],
        json!({ "corpus": corpus, "query": "salary", "k": 3 }),
    );
    let mut call = Box::pin(e.send(req));
    tokio::select! {
        biased;
        _ = &mut call => panic!("the hanging service answered"),
        () = async {
            while rec.all().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        } => {}
    }
    drop(call);
    let id: uuid::Uuid = sqlx::query_scalar("SELECT request_id FROM paid_operations WHERE resource_id = $1")
        .bind(&res)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!(
        e.wait_terminal(id).await,
        ("unresolved".into(), Some("upstream_failed".into()))
    );
    let finished: bool =
        sqlx::query_scalar("SELECT finished_at IS NOT NULL FROM paid_operations WHERE request_id = $1")
            .bind(id)
            .fetch_one(e.db())
            .await
            .unwrap();
    assert!(finished, "the hold records when it ended");
    // The owner closes the request row in its own statement just after it ends the hold.
    let mut outcome = String::new();
    for _ in 0..100 {
        outcome = sqlx::query_scalar("SELECT outcome FROM resource_requests WHERE id = $1")
            .bind(id)
            .fetch_one(e.db())
            .await
            .unwrap();
        if outcome != "started" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(outcome, "upstream_failed", "the request row is closed");
}

/// A managed search dropped while its reservation waits (its request row already committed)
/// closes that row as `client_disconnect` and reserves nothing.
#[tokio::test]
async fn a_managed_search_dropped_before_its_owner_closes_its_request_row() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, None, 10).await;
    let (origin, rec) = store_server().await;
    let (res, corpus) = setup(&e, &SERVICES[0], &origin, SERVICES[0].collection).await;
    let req = e.request(
        "POST",
        &format!("/_mw/api/v1/search/{res}/query"),
        false,
        &[("idempotency-key", &key())],
        json!({ "corpus": corpus, "query": "salary", "k": 3 }),
    );
    let lock = e.hold_budget().await;
    let outcome = e.outcome_after_drop(req, &res, e.reserve_waits()).await;
    assert_eq!(outcome, "client_disconnect");
    drop(lock);
    let held: i64 = sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE resource_id = $1")
        .bind(&res)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!((held, rec.all().len()), (0, 0), "nothing reserved or sent");
}

#[tokio::test]
async fn a_managed_search_rechecks_access_after_waiting_for_the_budget() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, None, 10).await;
    let (origin, rec) = store_server().await;
    let (res, corpus) = setup(&e, &SERVICES[0], &origin, SERVICES[0].collection).await;
    let mut lock = e.hold_budget().await;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    let call = search(&e, &res, json!({ "corpus": corpus, "query": "salary", "k": 3 }));
    tokio::pin!(call);
    tokio::select! {
        biased;
        _ = &mut call => panic!("search returned before its budget lock was released"),
        () = common::until(|| async {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (
                    SELECT 1 FROM pg_stat_activity
                    WHERE datname = current_database()
                      AND wait_event_type = 'Lock'
                      AND query LIKE '%app_budgets%'
                      AND $1 = ANY(pg_blocking_pids(pid))
                )",
            )
            .bind(blocker)
            .fetch_one(e.db())
            .await
            .unwrap()
        }) => {}
    }

    sqlx::query(
        "DELETE FROM user_corpus_grants WHERE principal_id = $1 AND resource_id = $2 AND corpus = $3",
    )
    .bind(e.user)
    .bind(&res)
    .bind(&corpus)
    .execute(e.db())
    .await
    .unwrap();
    lock.commit().await.unwrap();

    let (status, body) = call.await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["field"], "/corpus");
    let (holds, keys): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM paid_operations WHERE resource_id = $1),
                (SELECT count(*) FROM idempotency_keys WHERE app_id = $2 AND principal_id = $3)",
    )
    .bind(&res)
    .bind(&e.app)
    .bind(e.user)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(
        (holds, keys, rec.all().len()),
        (0, 0, 0),
        "nothing reserved or sent"
    );
}
