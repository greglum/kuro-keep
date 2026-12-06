//! Change grants at deterministic boundaries while a real search request is in flight.

use std::time::Duration;

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, Uri},
    routing::post,
};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use uuid::Uuid;

use crate::common::{Env, env, key, unique, until};

const RETURNED: &str = "salary-bands";
const UNRELATED: &str = "unrelated";
const EMBED: &str = "/v1/embed";
const QDRANT: &str = "/collections/docs/points/query";
const AZURE: &str = "/indexes('docs')/docs/search.post.search";

struct PausedHttp {
    origin: String,
    incoming: mpsc::Receiver<Pending>,
    server: JoinHandle<()>,
}

struct Pending {
    path: String,
    body: Value,
    reply: oneshot::Sender<Value>,
}

impl Pending {
    fn answer(self, body: Value) {
        self.reply.send(body).expect("upstream is waiting for the answer");
    }

    fn answer_embed(self) {
        self.answer(json!({ "embeddings": [vec![0.25; 16]], "input_tokens": 2 }));
    }
}

impl PausedHttp {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (arrived, incoming) = mpsc::channel::<Pending>(1);
        let app = Router::new()
            .route(
                "/{*path}",
                post(
                    async |State(arrived): State<mpsc::Sender<Pending>>,
                           uri: Uri,
                           Json(body): Json<Value>| {
                        let (reply, answer) = oneshot::channel();
                        arrived
                            .send(Pending {
                                path: uri.path().into(),
                                body,
                                reply,
                            })
                            .await
                            .unwrap();
                        Json(answer.await.unwrap())
                    },
                ),
            )
            .with_state(arrived);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            origin,
            incoming,
            server,
        }
    }

    async fn next(&mut self, path: &str) -> Pending {
        let pending = tokio::time::timeout(Duration::from_secs(5), self.incoming.recv())
            .await
            .unwrap_or_else(|_| panic!("no request reached {path}"))
            .expect("upstream server is running");
        assert_eq!(pending.path, path);
        pending
    }
}

impl Drop for PausedHttp {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct Corpus {
    resource: String,
    id: String,
}

impl Corpus {
    fn new() -> Self {
        Self {
            resource: unique("vec"),
            id: unique("c-"),
        }
    }

    async fn grant_user(&self, e: &Env) {
        sqlx::query("INSERT INTO user_corpus_grants (principal_id, resource_id, corpus) VALUES ($1, $2, $3)")
            .bind(e.user)
            .bind(&self.resource)
            .bind(&self.id)
            .execute(e.db())
            .await
            .unwrap();
    }

    async fn grant_app(&self, e: &Env) {
        sqlx::query("INSERT INTO app_corpus_grants (app_id, resource_id, corpus) VALUES ($1, $2, $3)")
            .bind(&e.app)
            .bind(&self.resource)
            .bind(&self.id)
            .execute(e.db())
            .await
            .unwrap();
    }

    async fn grant_documents(&self, e: &Env) {
        sqlx::query(
            "INSERT INTO document_grants (principal_id, resource_id, corpus, document_id)
                    SELECT $1, $2, $3, unnest($4::text[]) ON CONFLICT DO NOTHING",
        )
        .bind(e.user)
        .bind(&self.resource)
        .bind(&self.id)
        .bind([RETURNED, UNRELATED].as_slice())
        .execute(e.db())
        .await
        .unwrap();
    }

    async fn revoke(&self, e: &Env, document: Option<&str>) {
        let query = match document {
            Some(doc) => sqlx::query("DELETE FROM document_grants WHERE principal_id = $1 AND resource_id = $2 AND corpus = $3 AND document_id = $4")
                .bind(e.user).bind(&self.resource).bind(&self.id).bind(doc),
            None => sqlx::query("DELETE FROM user_corpus_grants WHERE principal_id = $1 AND resource_id = $2 AND corpus = $3")
                .bind(e.user).bind(&self.resource).bind(&self.id),
        };
        assert_eq!(query.execute(e.db()).await.unwrap().rows_affected(), 1);
    }

    async fn search(&self, e: &Env, legacy: bool) -> (StatusCode, Value) {
        let path = if legacy {
            format!("/_mw/api/v1/vector/{}/search", self.resource)
        } else {
            format!("/_mw/api/v1/search/{}/query", self.resource)
        };
        e.call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            json!({ "corpus": self.id, "query": "salary", "k": 3 }),
        )
        .await
    }
}

async fn embedding(e: &Env, http: &PausedHttp) -> String {
    let id = unique("emb");
    let mut cfg = e.model_config(16);
    cfg["endpoint"] = json!(http.origin);
    e.create_resource(&id, "model", cfg).await;
    e.grant(&id, "model.embed").await;
    id
}

const PRICE: i64 = 4_000;

async fn http_corpus(e: &Env, http: &PausedHttp, embedding: Option<&str>) -> Corpus {
    let protocol = if embedding.is_some() {
        "qdrant"
    } else {
        "azure_ai_search"
    };
    let connection = unique("st-");
    let secret = e.secret_value(&connection, "fixture-key");
    let (status, body) = e
        .create_connection(json!({
            "id": connection, "display_name": protocol, "protocol": protocol, "preset": protocol,
            "base_url": http.origin, "allow_private_network": true,
            "auth": { "kind": "api_key_header", "secret": secret }
        }))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let corpus = Corpus::new();
    let mut mapping = json!({
        "id": corpus.id, "title": "Test corpus", "collection": "docs",
        "fields": { "document": "doc_id", "text": "body" },
        "visibility": { "field": { "name": "visibility", "public": "corpus" } }
    });
    if let Some(embedding) = embedding {
        mapping["embedding_resource"] = json!(embedding);
        mapping["embedding_model"] = json!("fixture-embed");
        mapping["model_version"] = json!("1");
        mapping["dimension"] = json!(16);
    }
    let mut cfg = json!({ "connection": connection, "corpora": [mapping] });
    if embedding.is_none() {
        cfg["micros_per_query"] = json!(PRICE);
    }
    e.create_resource(&corpus.resource, "vector", cfg).await;
    e.grant(&corpus.resource, "search.query").await;
    corpus.grant_app(e).await;
    corpus.grant_user(e).await;
    corpus.grant_documents(e).await;
    corpus
}

fn document(id: &str, visibility: &str) -> Value {
    json!({ "doc_id": id, "visibility": visibility, "body": "Test chunk" })
}

fn qdrant_answer(payload: Value) -> Value {
    json!({ "result": { "points": [{ "score": 0.9, "payload": payload }] } })
}

fn assert_search_error(body: &Value, code: &str) {
    assert_eq!(body["error"]["code"], code, "{body}");
    if code == "forbidden" {
        assert_eq!(body["error"]["field"], "/corpus");
    }
    assert!(
        body.get("results").is_none() && body.get("matches").is_none(),
        "{body}"
    );
}

fn assert_result(body: &Value, document: &str) {
    assert_eq!(body["results"][0]["source"]["document_id"], document, "{body}");
    assert_eq!(body["results"].as_array().unwrap().len(), 1);
}

async fn assert_settled(e: &Env, body: &Value, paid_resource: &str, outcome: &str, price: Option<i64>) {
    let id: Uuid = body["request_id"]
        .as_str()
        .or_else(|| body["error"]["request_id"].as_str())
        .expect("request id")
        .parse()
        .unwrap();
    let (state, cost, observed): (String, i64, String) = sqlx::query_as(
        "SELECT p.state, p.cost_micros, r.outcome FROM paid_operations p
         JOIN resource_requests r ON r.id = p.request_id
         WHERE p.request_id = $1 AND p.resource_id = $2",
    )
    .bind(id)
    .bind(paid_resource)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(state, "settled");
    assert_eq!(observed, outcome);
    if let Some(price) = price {
        assert_eq!(cost, price);
    } else {
        assert!(cost > 0, "the embedding was charged");
    }
}

#[tokio::test]
async fn store_search_revalidates_grants_after_embed_and_after_rank_without_false_conflict() {
    let e = env(|l| l.sql_timeout_ms = 10_000).await;
    e.budget(1_000_000, None, 10).await;
    let mut http = PausedHttp::start().await;
    let emb = embedding(&e, &http).await;
    let corpus = http_corpus(&e, &http, Some(&emb)).await;

    let ((status, body), ()) = tokio::join!(corpus.search(&e, false), async {
        let embed = http.next(EMBED).await;
        corpus.revoke(&e, Some(RETURNED)).await;
        embed.answer_embed();
        let rank = http.next(QDRANT).await;
        assert_eq!(
            rank.body.pointer("/filter/must/0/should/1/match/any"),
            Some(&json!([UNRELATED]))
        );
        rank.answer(qdrant_answer(document("public-guide", "corpus")));
    });
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_result(&body, "public-guide");

    let ((status, body), ()) = tokio::join!(corpus.search(&e, false), async {
        let embed = http.next(EMBED).await;
        corpus.revoke(&e, None).await;
        embed.answer_embed();
    });
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_search_error(&body, "forbidden");
    assert!(matches!(
        http.incoming.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_settled(&e, &body, &emb, "forbidden", None).await;
    corpus.grant_user(&e).await;

    for (revoked, expected, outcome) in [
        (Some(RETURNED), StatusCode::CONFLICT, "conflict"),
        (Some(UNRELATED), StatusCode::OK, "ok"),
        (None, StatusCode::FORBIDDEN, "forbidden"),
    ] {
        corpus.grant_documents(&e).await;
        let ((status, body), ()) = tokio::join!(corpus.search(&e, false), async {
            http.next(EMBED).await.answer_embed();
            let rank = http.next(QDRANT).await;
            corpus.revoke(&e, revoked).await;
            rank.answer(qdrant_answer(document(RETURNED, "restricted")));
        });
        assert_eq!(status, expected, "{body}");
        if expected == StatusCode::OK {
            assert_result(&body, RETURNED);
        } else {
            assert_search_error(&body, outcome);
        }
    }
}

#[tokio::test]
async fn pgvector_search_revalidates_corpus_grants_after_embed_and_after_rank() {
    let e = env(|l| l.sql_timeout_ms = 10_000).await;
    e.budget(1_000_000, None, 10).await;
    let mut http = PausedHttp::start().await;
    let emb = embedding(&e, &http).await;
    let corpus = Corpus::new();
    let reader = e.secret("vec-reader", Some("mw_vector_reader"));
    e.create_resource(
        &corpus.resource,
        "vector",
        json!({ "database_url": reader, "schema": "vec" }),
    )
    .await;
    e.grant(&corpus.resource, "vector.search").await;
    corpus.grant_app(&e).await;
    corpus.grant_user(&e).await;
    sqlx::query(
        "INSERT INTO vec.corpora (id, title, embedding_resource, embedding_model, model_version, dimension)
                VALUES ($1, 'Test corpus', $2, 'fixture-embed', '1', 16)",
    )
    .bind(&corpus.id)
    .bind(&emb)
    .execute(e.db())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO vec.documents VALUES ($1, 'public-guide', 'Guide', 'handbook/public', 'corpus')",
    )
    .bind(&corpus.id)
    .execute(e.db())
    .await
    .unwrap();
    sqlx::query("INSERT INTO vec.chunks VALUES ($1, 'public-guide', 0, 'Test chunk', $2::vector)")
        .bind(&corpus.id)
        .bind(json!(vec![0.25; 16]).to_string())
        .execute(e.db())
        .await
        .unwrap();

    let ((status, body), ()) = tokio::join!(corpus.search(&e, true), async {
        let embed = http.next(EMBED).await;
        corpus.revoke(&e, None).await;
        embed.answer_embed();
    });
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_search_error(&body, "forbidden");
    assert_settled(&e, &body, &emb, "forbidden", None).await;
    corpus.grant_user(&e).await;

    // The rank statement is the first read of chunks. Wait until it blocks on our lock.
    let mut lock = e.db().begin().await.unwrap();
    sqlx::query("LOCK TABLE vec.chunks IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    let ((status, body), ()) = tokio::join!(corpus.search(&e, true), async {
        http.next(EMBED).await.answer_embed();
        until(|| async {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database()
                 AND query LIKE '%FROM vec.chunks%' AND $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(e.db())
            .await
            .unwrap()
        })
        .await;
        corpus.revoke(&e, None).await;
        lock.commit().await.unwrap();
    });
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_search_error(&body, "forbidden");
    assert_settled(&e, &body, &emb, "forbidden", None).await;
}

#[tokio::test]
async fn managed_search_settles_and_refuses_on_post_answer_revocation() {
    let e = env(|l| l.sql_timeout_ms = 10_000).await;
    e.budget(1_000_000, None, 10).await;
    let mut http = PausedHttp::start().await;
    let corpus = http_corpus(&e, &http, None).await;
    for (revoked, expected, outcome) in [
        (Some(RETURNED), StatusCode::CONFLICT, "conflict"),
        (Some(UNRELATED), StatusCode::OK, "ok"),
        (None, StatusCode::FORBIDDEN, "forbidden"),
    ] {
        corpus.grant_documents(&e).await;
        let ((status, body), ()) = tokio::join!(corpus.search(&e, false), async {
            let rank = http.next(AZURE).await;
            corpus.revoke(&e, revoked).await;
            let mut payload = document(RETURNED, "restricted");
            payload["@search.score"] = json!(0.9);
            rank.answer(json!({ "value": [payload] }));
        });
        assert_eq!(status, expected, "{body}");
        if expected == StatusCode::OK {
            assert_result(&body, RETURNED);
        } else {
            assert_search_error(&body, outcome);
        }
        assert_settled(&e, &body, &corpus.resource, outcome, Some(PRICE)).await;
    }
}
