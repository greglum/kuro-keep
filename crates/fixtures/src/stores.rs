//! Vector store doubles for development and tests. No index, no network. One HTTP server answers
//! every HTTP store by path, and a RESP listener answers Redis (`stores_resp.rs`):
//!
//! - `…/collections/{c}/points/query`: Qdrant (`result.points[]` with `score` and `payload`).
//! - `…/{index}/_search`: OpenSearch (body has `query.knn`) and Elasticsearch (top-level `knn`),
//!   both `hits.hits[]` with `_score` and `_source`.
//! - `…/api/v2/tenants/{t}/databases/{d}/collections/{id}/query`: Chroma, column-major.
//! - `…/v1/search/{collection}/near-vector`: Weaviate (`results[]` with `properties` and
//!   `metadata.distance`).
//! - `…/v2/vectordb/entities/search`: Milvus (`{code: 0, data: [{distance, …fields}]}`).
//! - `…/query`: Pinecone (`matches[]` with `score` and `metadata`).
//! - `…/indexes('{index}')/docs/search.post.search`: Azure AI Search (`value[]` with `@search.score`).
//! - `…/knowledgebases/{id}/retrieve`: Bedrock Knowledge Bases (`retrievalResults[]` with
//!   `content.text`, `metadata`, `location` and `score`).
//! - `…/servingConfigs/{id}:search`: Vertex AI Search (`results[].chunk` with `content`,
//!   `relevanceScore` and `documentMetadata.structData`).
//!
//! The store holds two documents: `public-guide` (visibility `corpus`) and `salary-bands`
//! (visibility `restricted`). It ranks `salary-bands` first, but returns it only when the
//! request's filter (or its bound parameters) names it, the way a store applies a filter on the
//! granted ids; so a request without the grant never sees it. A collection, index or namespace
//! named `broken` answers an error, and one named `leaky` returns `salary-bands` whatever the
//! filter (a store that ignored it). One named `hang` records the request and never answers.
//! Payloads use the field names `doc_id`, `body`, `title`, `url`, `visibility`, `year` and `secret`.
//! Every request is recorded.
//!
//! Also compiled into the resources crate's tests (`#[path]`), so it uses only dependencies both
//! crates have: axum, tokio, serde_json.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

#[path = "stores_resp.rs"]
mod resp;
pub use resp::spawn_redis;

/// One request as it arrived. Read by the resources crate's tests, not the binary.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Seen {
    /// The path and query string.
    pub path: String,
    /// `authorization`, `api-key`, `x-chroma-token`, `x-pinecone-api-version`, `x-amz-date` and
    /// `x-amz-security-token`, when sent;
    /// Redis: `auth` (`user password`).
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

// Read by the resources crate's tests, not the binary.
#[allow(dead_code)]
impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
pub struct Recorder {
    seen: Mutex<Vec<Seen>>,
}

// Read by the resources crate's tests, not the binary.
#[allow(dead_code)]
impl Recorder {
    pub fn all(&self) -> Vec<Seen> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn push(&self, s: Seen) {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).push(s);
    }
}

type Shared = Arc<Recorder>;

/// Serve on `addr` (port 0 for ephemeral). Returns the bound address and the recorder.
pub async fn spawn(addr: SocketAddr) -> Result<(SocketAddr, Shared), String> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| e.to_string())?;
    let bound = listener.local_addr().map_err(|e| e.to_string())?;
    let rec = Arc::new(Recorder::default());
    let app = Router::new()
        .route("/{*path}", post(dispatch))
        .with_state(rec.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((bound, rec))
}

/// `fixtures stores --listen 127.0.0.1:9094 --redis-listen 127.0.0.1:9095`
pub async fn run(args: &[String]) -> Result<(), String> {
    let listen = args
        .windows(2)
        .find(|w| w[0] == "--listen")
        .map(|w| w[1].clone())
        .unwrap_or_else(|| "127.0.0.1:9094".into());
    let addr: SocketAddr = listen.parse().map_err(|e| format!("invalid --listen: {e}"))?;
    let redis: SocketAddr = args
        .windows(2)
        .find(|w| w[0] == "--redis-listen")
        .map_or("127.0.0.1:9095", |w| w[1].as_str())
        .parse()
        .map_err(|e| format!("invalid --redis-listen: {e}"))?;
    let (bound, rec) = spawn(addr).await?;
    let redis = spawn_redis(redis, rec).await?;
    eprintln!("vector store fixture listening on http://{bound} and redis://{redis}");
    std::future::pending::<()>().await;
    Ok(())
}

/// The documents a store returns for a request: `salary-bands` only when `filter` names it (or
/// the store is `leaky`). `name` holds the path and any collection or namespace in the body.
fn matching(name: &str, filter: &str, k: usize) -> Vec<(f64, Value, &'static str)> {
    let leaky = name.contains("leaky");
    documents()
        .into_iter()
        .filter(|(_, p, _)| p["visibility"] == "corpus" || leaky || filter.contains("salary-bands"))
        .take(k)
        .collect()
}

fn documents() -> [(f64, Value, &'static str); 2] {
    [
        (
            0.91,
            json!({ "doc_id": "salary-bands", "title": "Salary bands", "url": "handbook/salaries",
                    "visibility": "restricted", "year": 2024, "secret": "never returned" }),
            "Confidential salary bands for field staff.",
        ),
        (
            0.62,
            json!({ "doc_id": "public-guide", "title": "Public guide", "url": "handbook/public",
                    "visibility": "corpus", "year": 2023, "secret": "never returned" }),
            "Trail maps and visitor hours for the northern plains.",
        ),
    ]
}

async fn dispatch(
    State(rec): State<Shared>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let kept = [
        "authorization",
        "api-key",
        "x-chroma-token",
        "x-pinecone-api-version",
        "x-amz-date",
        "x-amz-security-token",
    ];
    rec.push(Seen {
        path: uri
            .path_and_query()
            .map_or_else(|| uri.path().to_owned(), |p| p.to_string()),
        headers: kept
            .iter()
            .filter_map(|n| Some((n.to_string(), headers.get(*n)?.to_str().ok()?.to_owned())))
            .collect(),
        body: body.clone(),
    });
    let path = uri.path();
    let name = format!("{path} {} {}", body["collectionName"], body["namespace"]);
    if name.contains("hang") {
        std::future::pending::<()>().await;
    }
    if name.contains("broken") {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "fixture failure" })),
        )
            .into_response();
    }
    // The filter as a store sees it: the restricted document matches only when named.
    let filter = [
        &body["filter"],
        &body["knn"]["filter"],
        &body["query"]["knn"],
        &body["where"],
        &body["exprParams"],
        &body["retrievalConfiguration"],
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<String>();
    let k = body["limit"]
        .as_u64()
        .or_else(|| body["size"].as_u64())
        .or_else(|| body["n_results"].as_u64())
        .or_else(|| body["topK"].as_u64())
        .or_else(|| body["top"].as_u64())
        .or_else(|| body["pageSize"].as_u64())
        .or_else(|| {
            let c = &body["retrievalConfiguration"];
            c["vectorSearchConfiguration"]["numberOfResults"]
                .as_u64()
                .or_else(|| c["managedSearchConfiguration"]["numberOfResults"].as_u64())
        })
        .unwrap_or(10) as usize;
    let hits = matching(&name, &filter, k);
    let with_text = |p: &Value, text: &str| {
        let mut p = p.clone();
        p["body"] = json!(text);
        p
    };
    let answer = if path.ends_with("/points/query") {
        let points: Vec<Value> = hits
            .iter()
            .map(|(s, p, text)| {
                let mut p = p.clone();
                p["body"] = json!(text);
                json!({ "id": 1, "version": 1, "score": s, "payload": p })
            })
            .collect();
        json!({ "result": { "points": points }, "status": "ok", "time": 0.001 })
    } else if path.ends_with("/_search") {
        let hits: Vec<Value> = hits
            .iter()
            .map(|(s, p, text)| {
                let mut p = p.clone();
                p["body"] = json!(text);
                json!({ "_index": "fixture", "_id": p["doc_id"], "_score": s, "_source": p })
            })
            .collect();
        json!({ "took": 1, "timed_out": false, "hits": { "total": { "value": hits.len(), "relation": "eq" }, "hits": hits } })
    } else if path.ends_with("/query") && path.contains("/api/v2/") {
        let ids: Vec<Value> = hits.iter().map(|(_, p, _)| p["doc_id"].clone()).collect();
        let docs: Vec<&str> = hits.iter().map(|(_, _, t)| *t).collect();
        let metas: Vec<&Value> = hits.iter().map(|(_, p, _)| p).collect();
        let dists: Vec<f64> = hits.iter().map(|(s, _, _)| 1.0 - s).collect();
        json!({ "ids": [ids], "documents": [docs], "metadatas": [metas], "distances": [dists],
                "include": ["documents", "metadatas", "distances"] })
    } else if path.ends_with("/near-vector") {
        let results: Vec<Value> = hits
            .iter()
            .map(|(s, p, t)| json!({ "id": "00000000-0000-4000-8000-000000000001", "properties": with_text(p, t), "metadata": { "distance": 1.0 - s } }))
            .collect();
        json!({ "results": results, "tookMs": 1 })
    } else if path.ends_with("/entities/search") {
        let data: Vec<Value> = hits
            .iter()
            .map(|(s, p, t)| {
                let mut d = with_text(p, t);
                d["id"] = json!(1);
                d["distance"] = json!(s);
                d
            })
            .collect();
        json!({ "code": 0, "cost": 0, "data": data })
    } else if path.ends_with("/search.post.search") {
        let value: Vec<Value> = hits
            .iter()
            .map(|(s, p, t)| {
                let mut d = with_text(p, t);
                d["@search.score"] = json!(s * 10.0);
                d
            })
            .collect();
        json!({ "@odata.context": "fixture", "value": value })
    } else if path.ends_with("/retrieve") {
        let results: Vec<Value> = hits
            .iter()
            .map(|(s, p, t)| json!({ "content": { "type": "TEXT", "text": t }, "metadata": p, "score": s,
                    "location": { "type": "S3", "s3Location": { "uri": format!("s3://fixture/{}", p["doc_id"].as_str().unwrap_or("")) } } }))
            .collect();
        json!({ "retrievalResults": results })
    } else if path.ends_with(":search") {
        let results: Vec<Value> = hits
            .iter()
            .map(|(s, p, t)| json!({ "id": p["doc_id"], "chunk": { "id": p["doc_id"], "content": t, "relevanceScore": s,
                    "documentMetadata": { "uri": "gs://fixture/doc", "title": p["title"], "structData": p } } }))
            .collect();
        json!({ "results": results, "totalSize": results.len() })
    } else if path.ends_with("/query") {
        let matches: Vec<Value> = hits
            .iter()
            .map(|(s, p, t)| json!({ "id": p["doc_id"], "score": s, "metadata": with_text(p, t) }))
            .collect();
        json!({ "matches": matches, "namespace": body["namespace"], "usage": { "readUnits": 1 } })
    } else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Json(answer).into_response()
}
