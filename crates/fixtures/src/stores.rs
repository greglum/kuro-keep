//! Qdrant, OpenSearch, Elasticsearch and Chroma search doubles for development and tests. No
//! index, no network. One server answers every store by path:
//!
//! - `…/collections/{c}/points/query`: Qdrant (`result.points[]` with `score` and `payload`).
//! - `…/{index}/_search`: OpenSearch (body has `query.knn`) and Elasticsearch (top-level `knn`),
//!   both `hits.hits[]` with `_score` and `_source`.
//! - `…/api/v2/tenants/{t}/databases/{d}/collections/{id}/query`: Chroma, column-major.
//!
//! The store holds two documents: `public-guide` (visibility `corpus`) and `salary-bands`
//! (visibility `restricted`). It ranks `salary-bands` first, but returns it only when the
//! request's filter names it, the way a store applies a filter on the granted ids; so a request
//! without the grant never sees it. A collection or index named `broken` answers 500, and one
//! named `leaky` returns `salary-bands` whatever the filter (a store that ignored it). Payloads
//! use the field names `doc_id`, `body`, `title`, `url`, `visibility`, `year` and `secret`.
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

/// One request as it arrived. Read by the resources crate's tests, not the binary.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Seen {
    pub path: String,
    /// `authorization`, `api-key` and `x-chroma-token`, when sent.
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

/// `fixtures stores --listen 127.0.0.1:9094`
pub async fn run(args: &[String]) -> Result<(), String> {
    let listen = args
        .windows(2)
        .find(|w| w[0] == "--listen")
        .map(|w| w[1].clone())
        .unwrap_or_else(|| "127.0.0.1:9094".into());
    let addr: SocketAddr = listen.parse().map_err(|e| format!("invalid --listen: {e}"))?;
    let (bound, _) = spawn(addr).await?;
    eprintln!("qdrant, opensearch, elasticsearch and chroma fixture listening on http://{bound}");
    std::future::pending::<()>().await;
    Ok(())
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
    let kept = ["authorization", "api-key", "x-chroma-token"];
    rec.seen.lock().unwrap_or_else(|p| p.into_inner()).push(Seen {
        path: uri.path().to_owned(),
        headers: kept
            .iter()
            .filter_map(|n| Some((n.to_string(), headers.get(*n)?.to_str().ok()?.to_owned())))
            .collect(),
        body: body.clone(),
    });
    let path = uri.path();
    if path.contains("/broken/") {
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
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<String>();
    let leaky = path.contains("/leaky/");
    let k = body["limit"]
        .as_u64()
        .or_else(|| body["size"].as_u64())
        .or_else(|| body["n_results"].as_u64())
        .unwrap_or(10) as usize;
    let hits: Vec<(f64, Value, &str)> = documents()
        .into_iter()
        .filter(|(_, p, _)| p["visibility"] == "corpus" || leaky || filter.contains("salary-bands"))
        .take(k)
        .collect();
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
    } else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Json(answer).into_response()
}
