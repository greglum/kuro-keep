#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! `search.query` on the vector-store adapters (Qdrant, OpenSearch, Elasticsearch, Chroma,
//! Weaviate, Milvus, Pinecone, Redis) against the protocol fixtures, through the app route: the credential header each store takes,
//! visibility sent inside the store query (so a restricted document appears only with its
//! grant), typed filters sent as data, unsupported filter ops refused before anything is
//! spent, declared metadata only, and a store that ignores the filter failing the search.

mod common;

use axum::http::StatusCode;
use common::{
    Env,
    connections::{redis_server, store_server},
    env, key, unique, until,
};
use serde_json::{Value, json};

const CHROMA_ID: &str = "3f2c1a9e-6b7d-4e8f-9a0b-1c2d3e4f5a6b";

struct Store {
    protocol: &'static str,
    auth: (&'static str, &'static str),
    /// The header the store saw, and its value.
    header: (&'static str, &'static str),
    /// Where the visibility filter sits in the recorded request body (`""`: the whole body, for
    /// stores whose values travel as parameters beside the filter).
    filter_at: &'static str,
}

const STORES: [Store; 8] = [
    Store {
        protocol: "qdrant",
        auth: ("api_key_header", "qdrant-key"),
        header: ("api-key", "qdrant-key"),
        filter_at: "/filter",
    },
    Store {
        protocol: "opensearch",
        auth: ("basic", "reader:pw"),
        header: ("authorization", "Basic cmVhZGVyOnB3"),
        filter_at: "/query/knn/embedding/filter",
    },
    Store {
        protocol: "elasticsearch",
        auth: ("api_key", "ZXM6a2V5"),
        header: ("authorization", "ApiKey ZXM6a2V5"),
        filter_at: "/knn/filter",
    },
    Store {
        protocol: "chroma",
        auth: ("api_key_header", "chroma-secret-value"),
        header: ("x-chroma-token", "chroma-secret-value"),
        filter_at: "/where",
    },
    Store {
        protocol: "weaviate",
        auth: ("bearer", "weaviate-key"),
        header: ("authorization", "Bearer weaviate-key"),
        filter_at: "/where",
    },
    Store {
        protocol: "milvus",
        auth: ("bearer", "reader:milvus-pw"),
        header: ("authorization", "Bearer reader:milvus-pw"),
        filter_at: "",
    },
    Store {
        protocol: "pinecone",
        auth: ("api_key_header", "pinecone-key"),
        header: ("api-key", "pinecone-key"),
        filter_at: "/filter",
    },
    Store {
        protocol: "redis",
        auth: ("basic", "reader:redis-pw"),
        header: ("auth", "reader redis-pw"),
        filter_at: "",
    },
];

fn mapping(protocol: &str, corpus: &str, emb: &str, collection: &str) -> Value {
    let chroma = protocol == "chroma";
    let mut c = json!({
        "id": corpus, "title": "Field handbook",
        "collection": if chroma { CHROMA_ID } else { collection },
        "embedding_resource": emb, "embedding_model": "fixture-embed", "model_version": "1", "dimension": 16,
        "fields": { "document": "doc_id", "title": "title", "source": "url" },
        "visibility": { "field": { "name": "visibility", "public": "corpus" } },
        "metadata": [{ "name": "year", "type": "number" }],
    });
    if !chroma {
        c["fields"]["text"] = json!("body");
        c["vector_field"] = json!("embedding");
    }
    if protocol == "pinecone" {
        c.as_object_mut().unwrap().remove("vector_field");
    }
    c
}

/// The fixture for a store: Redis speaks RESP on its own listener.
async fn server(s: &Store) -> (String, std::sync::Arc<common::store_fixture::Recorder>) {
    if s.protocol == "redis" {
        redis_server().await
    } else {
        store_server().await
    }
}

/// A store connection, a vector resource on it with one corpus, an embedding resource, and every
/// grant except document grants. Returns (resource, corpus).
async fn setup(e: &Env, s: &Store, origin: &str, collection: &str) -> (String, String) {
    let secret = e.secret_value(&unique("store-key"), s.auth.1);
    let auth = match s.auth.0 {
        "api_key_header" => json!({ "kind": "api_key_header", "secret": secret }),
        kind => json!({ "kind": kind, "secret": secret }),
    };
    let conn = unique("st-");
    let (status, v) = e
        .create_connection(
            json!({ "id": conn, "display_name": s.protocol, "protocol": s.protocol,
            "preset": s.protocol, "base_url": origin, "auth": auth, "allow_private_network": true }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert!(
        !v.to_string().contains(s.auth.1),
        "the connection answer never carries the secret: {v}"
    );
    let (emb, res, corpus) = (unique("emb"), unique("vec"), unique("c-"));
    e.create_resource(&emb, "model", e.model_config(16)).await;
    e.grant(&emb, "model.embed").await;
    let cfg = json!({ "connection": conn, "corpora": [mapping(s.protocol, &corpus, &emb, collection)] });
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
async fn every_store_filters_visibility_in_the_query_and_answers_one_shape() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, None, 10).await;
    for s in &STORES {
        let (origin, rec) = server(s).await;
        let (res, corpus) = setup(&e, s, &origin, "docs").await;
        let q =
            |filter: Value| json!({ "corpus": corpus, "query": "salary bands", "k": 5, "filter": filter });

        // No document grant: the store is asked for corpus-visible documents only.
        let (status, v) = search(&e, &res, q(json!([]))).await;
        assert_eq!(status, StatusCode::OK, "{}: {v}", s.protocol);
        assert_eq!(ids(&v), ["public-guide"], "{}", s.protocol);
        let first = &v["results"][0];
        assert_eq!(first["source"]["uri"], "handbook/public");
        assert_eq!(
            first["metadata"],
            json!({ "year": 2023 }),
            "{}: declared metadata only",
            s.protocol
        );
        assert!(!first["text"].as_str().unwrap().is_empty());
        assert_eq!(
            (
                v["trace"]["tier"].as_str(),
                v["trace"]["adapter"].as_str(),
                v["trace"]["visibility"].as_str()
            ),
            (Some("vector"), Some(s.protocol), Some("filtered_before_ranking"))
        );
        assert_eq!(v["usage"]["state"], "settled", "the query embedding is accounted");
        let text = v.to_string();
        assert!(
            !text.contains("never returned") && !text.contains(s.auth.1),
            "{}",
            s.protocol
        );
        let seen = rec.all();
        assert!(
            seen.iter().any(|x| x.header(s.header.0) == Some(s.header.1)),
            "{}: credential",
            s.protocol
        );
        let sent = seen.last().unwrap();
        if s.protocol == "pinecone" {
            assert_eq!(sent.header("x-pinecone-api-version"), Some("2026-07"));
        }
        let filter = sent
            .body
            .pointer(s.filter_at)
            .unwrap_or_else(|| panic!("{}: no filter in {}", s.protocol, sent.body));
        assert!(
            filter.to_string().contains("visibility"),
            "{}: {filter}",
            s.protocol
        );
        assert!(!filter.to_string().contains("salary-bands"));

        // With the grant, the granted id joins the visibility filter and the store returns it.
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
        let sent = rec.all().pop().unwrap();
        let filter = sent.body.pointer(s.filter_at).unwrap().to_string();
        assert!(
            filter.contains("salary-bands") && filter.contains("2020"),
            "{}: {filter}",
            s.protocol
        );

        // An op the field does not take is refused at its pointer before anything is sent or spent.
        let before = rec.all().len();
        let (status, v) = search(&e, &res, q(json!([{ "field": "year", "op": "ne", "value": 1 }]))).await;
        assert_eq!(
            (status, v["error"]["code"].as_str(), v["error"]["field"].as_str()),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Some("unsupported_option"),
                Some("/filter/0/op")
            )
        );
        let (status, v) = search(
            &e,
            &res,
            json!({ "corpus": corpus, "query": "x", "k": 1, "rerank": true }),
        )
        .await;
        assert_eq!(
            (status, v["error"]["field"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("/rerank"))
        );
        assert_eq!(
            rec.all().len(),
            before,
            "{}: refused before the store",
            s.protocol
        );
    }
}

#[tokio::test]
async fn a_store_that_ignores_the_filter_or_fails_is_upstream_failed() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, None, 10).await;
    for (s, collection) in [
        (&STORES[0], "leaky"),
        (&STORES[0], "broken"),
        (&STORES[6], "broken"),
        (&STORES[7], "leaky"),
        (&STORES[7], "broken"),
    ] {
        let (origin, _) = server(s).await;
        let (res, corpus) = setup(&e, s, &origin, collection).await;
        let (status, v) = search(&e, &res, json!({ "corpus": corpus, "query": "salary", "k": 3 })).await;
        assert_eq!(
            (status, v["error"]["code"].as_str()),
            (StatusCode::BAD_GATEWAY, Some("upstream_failed")),
            "{collection}"
        );
        assert!(!v.to_string().contains("Confidential"), "{collection}");
    }
}

/// A search dropped (the client gone, or the request timeout) while its reservation waits, while
/// the query embedding is still at the provider, or while the store ranks, closes its request row
/// as `client_disconnect` instead of leaving it `started`.
#[tokio::test]
async fn a_dropped_search_closes_its_request_row() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, None, 10).await;
    let (origin, rec) = store_server().await;
    for (query, store) in [
        ("salary", "reserve"),
        ("salary", "hang"),
        ("[[hang]] salary", "embed"),
    ] {
        let (res, corpus) = setup(&e, &STORES[0], &origin, store).await;
        let req = e.request(
            "POST",
            &format!("/_mw/api/v1/search/{res}/query"),
            false,
            &[("idempotency-key", &key())],
            json!({ "corpus": corpus, "query": query, "k": 3 }),
        );
        let (ranked, embeds) = (rec.all().len(), e.rec.total());
        let lock = if store == "reserve" {
            Some(e.hold_budget().await)
        } else {
            None
        };
        let began = async {
            match store {
                "reserve" => e.reserve_waits().await,
                "hang" => until(|| async { rec.all().len() > ranked }).await,
                _ => until(|| async { e.rec.total() > embeds }).await,
            }
        };
        let outcome = e.outcome_after_drop(req, &res, began).await;
        assert_eq!(outcome, "client_disconnect", "{store}");
        drop(lock);
    }
}
