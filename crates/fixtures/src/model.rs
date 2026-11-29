//! Deterministic model provider for development and tests. No model, no network, no spend.
//!
//! `POST /v1/generate` streams NDJSON lines: `{"type":"delta","text":..}`, then
//! `{"type":"usage","input_tokens":..,"output_tokens":..}` and `{"type":"done"}`. Markers in
//! the prompt select failure modes:
//! `[[slow]]` 150 ms between deltas, `[[long]]` 200 deltas, `[[fail-before]]` HTTP 502 before
//! any output, `[[fail-mid]]` an error line after two deltas, `[[no-usage]]` ends without
//! usage, `[[usage-then-fail]]` reports one input token per prompt character, then fails before
//! `done`, `[[hang]]` receives the request but never sends response headers.
//! `POST /v1/embed` returns hashed bag-of-words vectors (similar texts score closer) of the
//! requested dimension, plus `input_tokens`; an input containing `[[fail]]` returns 502, and one
//! containing `[[hang]]` is received but not answered until a test calls `Recorder::release_hung`
//! (never, in the binary).
//! `GET /v1/dispatches` reports how many requests arrived per `x-request-hash` header.
//!
//! This file is also compiled into the resources crate's tests (`#[path]`), so it uses only
//! dependencies both crates have: axum, tokio, futures, serde_json.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::serve;

#[derive(Default)]
pub struct Recorder {
    by_hash: Mutex<HashMap<String, u64>>,
    bodies: Mutex<Vec<Value>>,
    traceparents: Mutex<Vec<Option<String>>>,
    /// Set by `release_hung`; a hung embed request then answers.
    released: AtomicBool,
    release: tokio::sync::Notify,
}

// `total` and `count` are read by the resources crate's tests, not the binary.
#[allow(dead_code)]
impl Recorder {
    fn record(&self, headers: &HeaderMap) {
        let hash = headers
            .get("x-request-hash")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("none")
            .to_owned();
        let tp = headers
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        self.traceparents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(tp);
        let mut map = self.by_hash.lock().unwrap_or_else(|p| p.into_inner());
        *map.entry(hash).or_default() += 1;
    }

    fn record_body(&self, body: &Value) {
        self.bodies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(body.clone());
    }

    pub fn prompts(&self) -> Vec<Value> {
        self.bodies.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn traceparents(&self) -> Vec<Option<String>> {
        self.traceparents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn total(&self) -> u64 {
        self.by_hash
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .sum()
    }

    pub fn count(&self, hash: &str) -> u64 {
        let map = self.by_hash.lock().unwrap_or_else(|p| p.into_inner());
        map.get(hash).copied().unwrap_or(0)
    }

    /// Let every embed request held by `[[hang]]`, now or later, answer normally.
    pub fn release_hung(&self) {
        self.released.store(true, Ordering::SeqCst);
        self.release.notify_waiters();
    }

    async fn hang(&self) {
        loop {
            // Created before the check, so a release between the two still wakes it.
            let woken = self.release.notified();
            if self.released.load(Ordering::SeqCst) {
                return;
            }
            woken.await;
        }
    }
}

pub fn router(rec: Arc<Recorder>) -> Router {
    Router::new()
        .route("/v1/generate", post(generate))
        .route("/v1/embed", post(embed))
        .route("/v1/dispatches", get(dispatches))
        .with_state(rec)
}

/// Serve on `addr` (port 0 for ephemeral). Returns the bound address and the recorder.
pub async fn spawn(addr: SocketAddr) -> Result<(SocketAddr, Arc<Recorder>), String> {
    let rec = Arc::new(Recorder::default());
    let bound = serve::serve(addr, router(rec.clone())).await?;
    Ok((bound, rec))
}

/// `fixtures model --listen 127.0.0.1:9091`
pub async fn run(args: &[String]) -> Result<(), String> {
    let (bound, _) = spawn(serve::addr(args, "--listen", "127.0.0.1:9091")?).await?;
    eprintln!("model fixture listening on http://{bound}");
    serve::forever().await
}

fn tokens(chars: usize) -> u64 {
    chars.div_ceil(4) as u64
}

async fn generate(State(rec): State<Arc<Recorder>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    rec.record(&headers);
    rec.record_body(&body);
    let mut prompt = body["system"].as_str().unwrap_or_default().to_owned();
    let empty = Vec::new();
    let messages = body["messages"].as_array().unwrap_or(&empty);
    for m in messages {
        prompt.push_str(m["content"].as_str().unwrap_or_default());
    }
    let tools = body["tools"].as_array().cloned().unwrap_or_default();
    let last_role = messages.last().and_then(|m| m["role"].as_str()).unwrap_or("user");
    let chosen_tool = if !tools.is_empty() && last_role != "tool" {
        let mode = body["tool_choice"]["mode"].as_str();
        if mode == Some("named") {
            body["tool_choice"]["name"].as_str().map(str::to_owned)
        } else if mode == Some("required") || prompt.contains("[[tool-call]]") {
            tools.first().and_then(|t| t["name"].as_str()).map(str::to_owned)
        } else {
            None
        }
    } else {
        None
    };
    let tool_arg_override = if prompt.contains("[[tool-pii]]") {
        Some("{\"email\":\"alice@example.com\"}")
    } else {
        None
    };
    if prompt.contains("[[hang]]") {
        // Dropped when the client disconnects.
        std::future::pending::<()>().await;
    }
    if prompt.contains("[[fail-before]]") {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "fixture failure" })),
        )
            .into_response();
    }
    let max_tokens = body["max_tokens"].as_u64().unwrap_or(16) as usize;
    let last = messages
        .last()
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default();
    let mut words: Vec<String> = format!("Fixture answer: {last}")
        .split_whitespace()
        .filter(|w| !w.starts_with("[["))
        .map(|w| format!("{w} "))
        .collect();
    if prompt.contains("[[long]]") {
        words = (0..200).map(|i| format!("w{i} ")).collect();
    }
    words.truncate(max_tokens.max(1));
    let input_tokens = tokens(prompt.chars().count());
    let slow = prompt.contains("[[slow]]");
    let fail_mid = prompt.contains("[[fail-mid]]");
    let no_usage = prompt.contains("[[no-usage]]");
    let usage_then_fail = prompt.contains("[[usage-then-fail]]");
    let input_tokens = if usage_then_fail {
        prompt.chars().count() as u64
    } else {
        input_tokens
    };

    let (tx, rx) = mpsc::channel::<Bytes>(4);
    tokio::spawn(async move {
        let line = |v: Value| Bytes::from(format!("{v}\n"));
        let mut out_tokens = words.len();
        if let Some(tool_name) = chosen_tool {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT_CALL_ID: AtomicU64 = AtomicU64::new(1);
            let call_id = format!("call_fixture_{}", NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed));
            let full_args = tool_arg_override.unwrap_or("{\"query\":\"hello\"}");
            let mid = full_args.len() / 2;
            let (p1, p2) = full_args.split_at(mid);
            out_tokens = tokens(full_args.len()).max(1) as usize;
            if tx
                .send(line(json!({
                    "type": "tool_call_delta",
                    "index": 0,
                    "id": call_id,
                    "name": tool_name,
                    "arguments": p1,
                })))
                .await
                .is_err()
            {
                return;
            }
            if tx
                .send(line(json!({
                    "type": "tool_call_delta",
                    "index": 0,
                    "arguments": p2,
                })))
                .await
                .is_err()
            {
                return;
            }
            if tx
                .send(line(json!({ "type": "finish", "reason": "tool_calls" })))
                .await
                .is_err()
            {
                return;
            }
        } else {
            for (i, w) in words.iter().enumerate() {
                if slow {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                if fail_mid && i == 2 {
                    let _ = tx
                        .send(line(
                            json!({ "type": "error", "message": "fixture mid-stream failure" }),
                        ))
                        .await;
                    return;
                }
                if tx
                    .send(line(json!({ "type": "delta", "text": w })))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        if !no_usage {
            let usage = json!({ "type": "usage", "input_tokens": input_tokens, "output_tokens": out_tokens });
            if tx.send(line(usage)).await.is_err() {
                return;
            }
        }
        if usage_then_fail {
            let failure = json!({ "type": "error", "message": "fixture failure after usage" });
            let _ = tx.send(line(failure)).await;
            return;
        }
        let _ = tx.send(line(json!({ "type": "done" }))).await;
    });
    serve::stream("application/x-ndjson", rx)
}

/// FNV-1a, so vectors are stable across runs and Rust versions.
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

pub fn embed_text(text: &str, dim: usize) -> Vec<f32> {
    let mut v = vec![0f32; dim.max(1)];
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let h = fnv(&word.to_lowercase());
        let idx = (h % v.len() as u64) as usize;
        v[idx] += if h & (1 << 63) == 0 { 1.0 } else { -1.0 };
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    } else {
        v[0] = 1.0;
    }
    v
}

async fn embed(State(rec): State<Arc<Recorder>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    rec.record(&headers);
    let dim = body["dimensions"].as_u64().unwrap_or(8) as usize;
    let inputs: Vec<String> = body["inputs"]
        .as_array()
        .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    if inputs.iter().any(|s| s.contains("[[hang]]")) {
        // Dropped when the client disconnects.
        rec.hang().await;
    }
    if inputs.iter().any(|s| s.contains("[[fail]]")) {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "fixture failure" })),
        )
            .into_response();
    }
    let input_tokens: u64 = inputs.iter().map(|s| tokens(s.chars().count())).sum();
    let embeddings: Vec<Vec<f32>> = inputs.iter().map(|s| embed_text(s, dim)).collect();
    Json(json!({ "embeddings": embeddings, "input_tokens": input_tokens })).into_response()
}

async fn dispatches(State(rec): State<Arc<Recorder>>) -> Json<Value> {
    let map = rec.by_hash.lock().unwrap_or_else(|p| p.into_inner()).clone();
    Json(json!({ "total": map.values().sum::<u64>(), "by_hash": map }))
}
