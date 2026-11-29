//! Connection helpers: the in-process OpenAI-compatible fixture, connection and model-resource
//! creation, and calls through the paid generate and embed routes.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Env, key, openai_fixture, store_fixture, unique, vendor_fixture};

pub use openai_fixture::Recorder as OpenAiRecorder;
pub use vendor_fixture::Recorder as VendorRecorder;

/// A fresh OpenAI-compatible fixture on 127.0.0.1. Returns its origin (no path) and recorder.
pub async fn openai_server() -> (String, Arc<OpenAiRecorder>) {
    let (addr, rec) = openai_fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("openai fixture");
    (format!("http://{addr}"), rec)
}

/// A fresh Anthropic, Gemini and Cohere fixture on 127.0.0.1. Returns its origin and recorder.
pub async fn vendor_server() -> (String, Arc<VendorRecorder>) {
    let (addr, rec) = vendor_fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("vendor fixture");
    (format!("http://{addr}"), rec)
}

/// A fresh HTTP vector store fixture (Qdrant, OpenSearch, Elasticsearch, Chroma, Weaviate, Milvus,
/// Pinecone) on 127.0.0.1.
pub async fn store_server() -> (String, Arc<store_fixture::Recorder>) {
    let (addr, rec) = store_fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("store fixture");
    (format!("http://{addr}"), rec)
}

/// A fresh Redis (RESP) fixture on 127.0.0.1. Returns its `redis://` origin and recorder.
pub async fn redis_server() -> (String, Arc<store_fixture::Recorder>) {
    let rec = Arc::new(store_fixture::Recorder::default());
    let addr = store_fixture::spawn_redis("127.0.0.1:0".parse().expect("addr"), rec.clone())
        .await
        .expect("redis fixture");
    (format!("redis://{addr}"), rec)
}

/// A port nothing listens on: bound, then released.
pub async fn closed_port() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    l.local_addr().expect("addr").port()
}

/// A raw TCP listener on 127.0.0.1 that counts accepted connections and never answers.
/// Proves that a refused destination was never connected to, not merely that a request failed.
pub async fn counting_listener() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = l.local_addr().expect("addr").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let counter = accepts.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = l.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            held.push(socket);
        }
    });
    (port, accepts)
}

/// `event:` and `data:` pairs from an SSE body.
pub fn sse(text: &str) -> Vec<(String, Value)> {
    text.split("\n\n")
        .filter_map(|block| {
            let mut name = None;
            let mut data = Value::Null;
            for line in block.lines() {
                if let Some(n) = line.strip_prefix("event:") {
                    name = Some(n.trim().to_owned());
                } else if let Some(d) = line.strip_prefix("data:") {
                    data = serde_json::from_str(d.trim()).unwrap_or(Value::Null);
                }
            }
            Some((name?, data))
        })
        .collect()
}

impl Env {
    /// A file secret reference holding `value`.
    pub fn secret_value(&self, name: &str, value: &str) -> String {
        let path = self.dir.join(name);
        std::fs::write(&path, value).expect("secret");
        format!("file:{}", path.display())
    }

    pub async fn create_connection(&self, body: Value) -> (StatusCode, Value) {
        self.call("POST", "/api/v1/admin/connections", &[], body).await
    }

    /// A connection (asserted created) plus a model resource on it, granted both operations.
    /// Returns the resource id.
    pub async fn connected_model(&self, connection: Value, model: Value) -> String {
        let (s, v) = self.create_connection(connection.clone()).await;
        assert_eq!(s, StatusCode::CREATED, "connection: {v}");
        let res = unique("res");
        let mut cfg = model;
        cfg["connection"] = connection["id"].clone();
        self.create_resource(&res, "model", cfg).await;
        self.grant(&res, "model.generate").await;
        self.grant(&res, "model.embed").await;
        res
    }

    /// Generate through the app route. Returns the status, the SSE events and the request id.
    pub async fn generate(
        &self,
        res: &str,
        prompt: &str,
    ) -> (StatusCode, Vec<(String, Value)>, Option<Uuid>) {
        let body = json!({ "messages": [{ "role": "user", "content": prompt }], "max_tokens": 16 });
        self.generate_body(res, body).await
    }

    /// Generate with a full request body (system prompt, several turns).
    pub async fn generate_body(
        &self,
        res: &str,
        body: Value,
    ) -> (StatusCode, Vec<(String, Value)>, Option<Uuid>) {
        let path = format!("/_mw/api/v1/models/{res}/generate");
        let (s, v) = self
            .call("POST", &path, &[("idempotency-key", &key())], body)
            .await;
        let events = v.as_str().map(sse).unwrap_or_default();
        let id = events
            .first()
            .and_then(|(_, d)| d["request_id"].as_str())
            .and_then(|s| s.parse().ok());
        (s, events, id)
    }

    pub async fn embed(&self, res: &str, inputs: &[&str]) -> (StatusCode, Value) {
        self.embed_body(res, json!({ "inputs": inputs })).await
    }

    /// Embed with a full request body (`purpose`).
    pub async fn embed_body(&self, res: &str, body: Value) -> (StatusCode, Value) {
        let path = format!("/_mw/api/v1/models/{res}/embed");
        self.call("POST", &path, &[("idempotency-key", &key())], body)
            .await
    }

    /// The single paid operation recorded for a resource.
    pub async fn only_op(&self, res: &str) -> Uuid {
        sqlx::query_scalar(
            "SELECT request_id FROM paid_operations WHERE resource_id = $1 ORDER BY reserved_at DESC LIMIT 1",
        )
        .bind(res)
        .fetch_one(self.db())
        .await
        .expect("operation")
    }
}
