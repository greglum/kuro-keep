//! OpenAI-compatible protocol double for development and tests. No model, no network, no spend.
//!
//! `POST /v1/chat/completions` (and `/openai/v1/...`) with `stream: true` answers SSE chunks
//! `data: {..}` with `choices[0].delta.content`, a final usage-only chunk when
//! `stream_options.include_usage` is set, then `data: [DONE]`. Markers in the last message:
//! `[[status-400]]`, `[[status-429]]`, `[[status-500]]` answer that status before any output;
//! `[[fail-mid]]` sends an error chunk after two deltas; `[[finish-error]]` ends with
//! `finish_reason: "error"`; `[[no-usage]]` omits usage; `[[hang]]` never sends headers;
//! `[[reply]]` answers the rest of the last message verbatim as one delta (decision tests).
//! `POST /v1/embeddings` returns `data[].embedding` of `dimensions` (default 8) with
//! `usage.prompt_tokens`; an input containing `[[fail]]` returns 500.
//! Every request is recorded with its path, auth header names, `api-version` query and body.
//!
//! This file is also compiled into the resources crate's tests (`#[path]`), so it uses only
//! dependencies both crates have: axum, tokio, futures, serde_json.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Query, State},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// One request as it arrived. Read by the resources crate's tests, not the binary.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Seen {
    pub path: String,
    pub authorization: Option<String>,
    pub api_key: Option<String>,
    pub api_version: Option<String>,
    pub body: Value,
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

    pub fn total(&self) -> usize {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

type Shared = Arc<Recorder>;

pub fn router(rec: Shared) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/embeddings", post(embeddings))
        .route("/openai/v1/chat/completions", post(chat))
        .route("/openai/v1/embeddings", post(embeddings))
        .with_state(rec)
}

/// Serve on `addr` (port 0 for ephemeral). Returns the bound address and the recorder.
pub async fn spawn(addr: SocketAddr) -> Result<(SocketAddr, Shared), String> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| e.to_string())?;
    let bound = listener.local_addr().map_err(|e| e.to_string())?;
    let rec = Arc::new(Recorder::default());
    let app = router(rec.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((bound, rec))
}

/// `fixtures openai --listen 127.0.0.1:9092`
pub async fn run(args: &[String]) -> Result<(), String> {
    let listen = args
        .windows(2)
        .find(|w| w[0] == "--listen")
        .map(|w| w[1].clone())
        .unwrap_or_else(|| "127.0.0.1:9092".into());
    let addr: SocketAddr = listen.parse().map_err(|e| format!("invalid --listen: {e}"))?;
    let (bound, _) = spawn(addr).await?;
    eprintln!("openai-compatible fixture listening on http://{bound}/v1");
    std::future::pending::<()>().await;
    Ok(())
}

fn record(rec: &Recorder, uri: &Uri, headers: &HeaderMap, q: &HashMap<String, String>, body: &Value) {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let seen = Seen {
        path: uri.path().to_owned(),
        authorization: header("authorization"),
        api_key: header("api-key"),
        api_version: q.get("api-version").cloned(),
        body: body.clone(),
    };
    rec.seen.lock().unwrap_or_else(|p| p.into_inner()).push(seen);
}

fn tokens(chars: usize) -> u64 {
    chars.div_ceil(4) as u64
}

fn status_marker(prompt: &str) -> Option<StatusCode> {
    [
        ("[[status-400]]", StatusCode::BAD_REQUEST),
        ("[[status-429]]", StatusCode::TOO_MANY_REQUESTS),
        ("[[status-500]]", StatusCode::INTERNAL_SERVER_ERROR),
    ]
    .into_iter()
    .find_map(|(m, s)| prompt.contains(m).then_some(s))
}

async fn chat(
    State(rec): State<Shared>,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    record(&rec, &uri, &headers, &q, &body);
    let empty = Vec::new();
    let messages = body["messages"].as_array().unwrap_or(&empty);
    let prompt: String = messages.iter().filter_map(|m| m["content"].as_str()).collect();
    if prompt.contains("[[hang]]") {
        std::future::pending::<()>().await;
    }
    if let Some(status) = status_marker(&prompt) {
        return (status, Json(json!({ "error": { "message": "fixture failure" } }))).into_response();
    }
    let last = messages
        .last()
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default();
    let mut words: Vec<String> = match last.split_once("[[reply]]") {
        Some((_, reply)) => vec![reply.to_owned()],
        None => format!("Fixture answer: {last}")
            .split_whitespace()
            .filter(|w| !w.starts_with("[["))
            .map(|w| format!("{w} "))
            .collect(),
    };
    let max_tokens = body["max_completion_tokens"]
        .as_u64()
        .or_else(|| body["max_tokens"].as_u64())
        .unwrap_or(16) as usize;
    words.truncate(max_tokens.max(1));
    let finish = if words.len() == max_tokens {
        "length"
    } else {
        "stop"
    };
    let usage =
        body["stream_options"]["include_usage"].as_bool() == Some(true) && !prompt.contains("[[no-usage]]");
    let fail_mid = prompt.contains("[[fail-mid]]");
    let finish_error = prompt.contains("[[finish-error]]");
    let input_tokens = tokens(prompt.chars().count());

    let (tx, rx) = mpsc::channel::<Bytes>(4);
    tokio::spawn(async move {
        let data = |v: Value| Bytes::from(format!("data: {v}\n\n"));
        let chunk = |delta: Value, reason: Value| {
            data(
                json!({ "object": "chat.completion.chunk", "choices": [{ "index": 0, "delta": delta, "finish_reason": reason }] }),
            )
        };
        if tx
            .send(chunk(json!({ "role": "assistant" }), Value::Null))
            .await
            .is_err()
        {
            return;
        }
        for (i, w) in words.iter().enumerate() {
            if fail_mid && i == 2 {
                let _ = tx
                    .send(data(
                        json!({ "error": { "message": "fixture mid-stream failure" } }),
                    ))
                    .await;
                return;
            }
            if tx
                .send(chunk(json!({ "content": w }), Value::Null))
                .await
                .is_err()
            {
                return;
            }
        }
        let reason = if finish_error { "error" } else { finish };
        if tx.send(chunk(json!({}), json!(reason))).await.is_err() {
            return;
        }
        if usage {
            // Usage details as OpenAI sends them (native values in the middleware's events).
            let u = json!({ "prompt_tokens": input_tokens, "completion_tokens": words.len(), "total_tokens": input_tokens + words.len() as u64,
                            "prompt_tokens_details": { "cached_tokens": 0 }, "completion_tokens_details": { "reasoning_tokens": 0 } });
            if tx.send(data(json!({ "choices": [], "usage": u }))).await.is_err() {
                return;
            }
        }
        let _ = tx.send(Bytes::from_static(b"data: [DONE]\n\n")).await;
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<_, std::convert::Infallible>(b), rx))
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn embeddings(
    State(rec): State<Shared>,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    record(&rec, &uri, &headers, &q, &body);
    let dim = body["dimensions"].as_u64().unwrap_or(8).max(1) as usize;
    let inputs: Vec<String> = body["input"]
        .as_array()
        .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    if inputs.iter().any(|s| s.contains("[[fail]]")) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "message": "fixture failure" } })),
        )
            .into_response();
    }
    let value = 1.0 / (dim as f32).sqrt();
    // Reverse order: clients must place vectors by `index`.
    let data: Vec<Value> = (0..inputs.len())
        .rev()
        .map(|i| json!({ "object": "embedding", "index": i, "embedding": vec![value; dim] }))
        .collect();
    let prompt_tokens: u64 = inputs.iter().map(|s| tokens(s.chars().count())).sum();
    Json(json!({ "object": "list", "data": data, "usage": { "prompt_tokens": prompt_tokens, "total_tokens": prompt_tokens } }))
        .into_response()
}
