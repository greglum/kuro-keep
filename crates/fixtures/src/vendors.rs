//! Anthropic Messages, Gemini (Gemini API and Vertex AI) and Cohere v2 protocol doubles for
//! development and tests. No model, no network, no spend. One server answers every protocol by
//! path suffix:
//!
//! - `…/v1/messages`: Anthropic SSE (`message_start`, `content_block_*`, `ping`,
//!   `message_delta`, `message_stop`).
//! - `…:streamGenerateContent`: Gemini SSE, `data:` chunks only, CRLF framed, no end marker.
//! - `…:batchEmbedContents` (Gemini API) and `…:predict` (Vertex AI, one instance) embeddings.
//! - `…/v2/chat`: Cohere SSE (`message-start`, `content-delta`, `message-end`); `…/v2/embed`.
//!
//! Markers in the prompt: `[[status-400]]`, `[[status-429]]`, `[[status-500]]` answer that status;
//! `[[fail-mid]]` fails after two deltas (an error event; Cohere just stops); `[[finish-error]]`
//! ends with a failing stop or finish reason; `[[no-usage]]` omits usage; `[[oversize]]` sends a
//! 256 KiB delta; `[[hang]]` never answers; `[[reply]]` answers the rest of the last text verbatim
//! as one delta. An embed input containing `[[fail]]` returns 500.
//! Embeddings have the requested dimension (default 8). Every request is recorded.
//!
//! Also compiled into the resources crate's tests (`#[path]`), so it uses only dependencies both
//! crates have: axum, tokio, futures, serde_json.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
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
    pub query: Option<String>,
    /// `authorization`, `x-api-key`, `x-goog-api-key` and `anthropic-version`, when sent.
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

    pub fn total(&self) -> usize {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).len()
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

/// `fixtures vendors --listen 127.0.0.1:9093`
pub async fn run(args: &[String]) -> Result<(), String> {
    let listen = args
        .windows(2)
        .find(|w| w[0] == "--listen")
        .map(|w| w[1].clone())
        .unwrap_or_else(|| "127.0.0.1:9093".into());
    let addr: SocketAddr = listen.parse().map_err(|e| format!("invalid --listen: {e}"))?;
    let (bound, _) = spawn(addr).await?;
    eprintln!("anthropic, gemini and cohere fixture listening on http://{bound}");
    std::future::pending::<()>().await;
    Ok(())
}

async fn dispatch(
    State(rec): State<Shared>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let kept = [
        "authorization",
        "x-api-key",
        "x-goog-api-key",
        "anthropic-version",
    ];
    let seen = Seen {
        path: uri.path().to_owned(),
        query: uri.query().map(str::to_owned),
        headers: kept
            .iter()
            .filter_map(|n| Some((n.to_string(), headers.get(*n)?.to_str().ok()?.to_owned())))
            .collect(),
        body: body.clone(),
    };
    rec.seen.lock().unwrap_or_else(|p| p.into_inner()).push(seen);
    let path = uri.path();
    if path.ends_with(":batchEmbedContents") || path.ends_with(":predict") || path.ends_with("/v2/embed") {
        return embed(path, &body);
    }
    let texts: Vec<&str> = if path.ends_with(":streamGenerateContent") {
        body["contents"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|c| c["parts"].as_array().into_iter().flatten())
            .filter_map(|p| p["text"].as_str())
            .collect()
    } else {
        body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["content"].as_str())
            .collect()
    };
    let prompt = texts.concat();
    if prompt.contains("[[hang]]") {
        std::future::pending::<()>().await;
    }
    for (marker, status) in [
        ("[[status-400]]", StatusCode::BAD_REQUEST),
        ("[[status-429]]", StatusCode::TOO_MANY_REQUESTS),
        ("[[status-500]]", StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        if prompt.contains(marker) {
            return (status, Json(json!({ "error": { "message": "fixture failure" } }))).into_response();
        }
    }
    let max = body["max_tokens"]
        .as_u64()
        .or_else(|| body["generationConfig"]["maxOutputTokens"].as_u64())
        .unwrap_or(16)
        .max(1) as usize;
    let last = texts.last().copied().unwrap_or_default();
    let mut words: Vec<String> = match last.split_once("[[reply]]") {
        Some((_, reply)) => vec![reply.to_owned()],
        None => format!("Fixture answer: {last}")
            .split_whitespace()
            .filter(|w| !w.starts_with("[["))
            .map(|w| format!("{w} "))
            .collect(),
    };
    words.truncate(max);
    if prompt.contains("[[oversize]]") {
        words.insert(0, "x".repeat(256 << 10));
    }
    let s = Script {
        input: prompt.chars().count().div_ceil(4) as u64,
        capped: words.len() == max,
        words,
        fail_mid: prompt.contains("[[fail-mid]]"),
        finish_error: prompt.contains("[[finish-error]]"),
        usage: !prompt.contains("[[no-usage]]"),
    };
    let frames = if path.ends_with("/v1/messages") {
        anthropic(&s)
    } else if path.ends_with(":streamGenerateContent") {
        gemini(&s)
    } else if path.ends_with("/v2/chat") {
        cohere(&s)
    } else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let stream = futures::stream::iter(frames.into_iter().map(Ok::<_, std::convert::Infallible>));
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

struct Script {
    input: u64,
    words: Vec<String>,
    capped: bool,
    fail_mid: bool,
    finish_error: bool,
    usage: bool,
}

fn event(name: &str, data: Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

fn anthropic(s: &Script) -> Vec<Bytes> {
    let usage = |v: Value| if s.usage { v } else { Value::Null };
    let mut out = vec![
        event(
            "message_start",
            json!({ "type": "message_start", "message": { "id": "msg_fixture", "type": "message", "role": "assistant", "content": [], "stop_reason": null, "usage": usage(json!({ "input_tokens": s.input, "output_tokens": 1, "cache_read_input_tokens": 0 })) } }),
        ),
        event(
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
        ),
        event("ping", json!({ "type": "ping" })),
    ];
    for (i, w) in s.words.iter().enumerate() {
        if s.fail_mid && i == 2 {
            out.push(event(
                "error",
                json!({ "type": "error", "error": { "type": "overloaded_error", "message": "Overloaded" } }),
            ));
            return out;
        }
        out.push(event("content_block_delta", json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": w } })));
    }
    let reason = match (s.finish_error, s.capped) {
        (true, _) => "fixture_failure",
        (_, true) => "max_tokens",
        _ => "end_turn",
    };
    out.push(event(
        "content_block_stop",
        json!({ "type": "content_block_stop", "index": 0 }),
    ));
    out.push(event(
        "message_delta",
        json!({ "type": "message_delta", "delta": { "stop_reason": reason, "stop_sequence": null }, "usage": usage(json!({ "output_tokens": s.words.len() })) }),
    ));
    out.push(event("message_stop", json!({ "type": "message_stop" })));
    out
}

fn gemini(s: &Script) -> Vec<Bytes> {
    let data = |v: Value| Bytes::from(format!("data: {v}\r\n\r\n"));
    let mut out = Vec::new();
    for (i, w) in s.words.iter().enumerate() {
        if s.fail_mid && i == 2 {
            out.push(data(json!({ "error": { "code": 500, "message": "fixture mid-stream failure", "status": "INTERNAL" } })));
            return out;
        }
        out.push(data(
            json!({ "candidates": [{ "content": { "role": "model", "parts": [{ "text": w }] }, "index": 0 }],
                              "usageMetadata": { "promptTokenCount": s.input, "totalTokenCount": s.input } }),
        ));
    }
    let reason = match (s.finish_error, s.capped) {
        (true, _) => "OTHER",
        (_, true) => "MAX_TOKENS",
        _ => "STOP",
    };
    let n = s.words.len() as u64;
    let mut last = json!({ "candidates": [{ "content": { "role": "model", "parts": [{ "text": "" }] }, "finishReason": reason, "index": 0 }] });
    if s.usage {
        last["usageMetadata"] =
            json!({ "promptTokenCount": s.input, "candidatesTokenCount": n, "totalTokenCount": s.input + n });
    }
    out.push(data(last));
    out
}

fn cohere(s: &Script) -> Vec<Bytes> {
    let mut out = vec![
        event(
            "message-start",
            json!({ "type": "message-start", "id": "fixture", "delta": { "message": { "role": "assistant" } } }),
        ),
        event(
            "content-start",
            json!({ "type": "content-start", "index": 0, "delta": { "message": { "content": { "type": "text", "text": "" } } } }),
        ),
    ];
    for (i, w) in s.words.iter().enumerate() {
        if s.fail_mid && i == 2 {
            return out;
        }
        out.push(event("content-delta", json!({ "type": "content-delta", "index": 0, "delta": { "message": { "content": { "text": w } } } })));
    }
    out.push(event("content-end", json!({ "type": "content-end", "index": 0 })));
    let reason = match (s.finish_error, s.capped) {
        (true, _) => "ERROR",
        (_, true) => "MAX_TOKENS",
        _ => "COMPLETE",
    };
    let n = s.words.len();
    let mut delta = json!({ "finish_reason": reason });
    if s.usage {
        delta["usage"] = json!({ "billed_units": { "input_tokens": s.input, "output_tokens": n },
                                 "tokens": { "input_tokens": s.input + 64, "output_tokens": n } });
    }
    out.push(event(
        "message-end",
        json!({ "type": "message-end", "delta": delta }),
    ));
    out
}

fn embed(path: &str, body: &Value) -> Response {
    let (texts, dim): (Vec<&str>, Option<u64>) = if path.ends_with(":predict") {
        let texts = body["instances"].as_array().into_iter().flatten();
        (
            texts.filter_map(|i| i["content"].as_str()).collect(),
            body["parameters"]["outputDimensionality"].as_u64(),
        )
    } else if path.ends_with("/v2/embed") {
        let texts = body["texts"].as_array().into_iter().flatten();
        (
            texts.filter_map(Value::as_str).collect(),
            body["output_dimension"].as_u64(),
        )
    } else {
        let reqs: Vec<&Value> = body["requests"].as_array().into_iter().flatten().collect();
        (
            reqs.iter()
                .filter_map(|r| r["content"]["parts"][0]["text"].as_str())
                .collect(),
            reqs.first()
                .and_then(|r| r["embedContentConfig"]["outputDimensionality"].as_u64()),
        )
    };
    if texts.iter().any(|t| t.contains("[[fail]]")) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "message": "fixture failure" } })),
        )
            .into_response();
    }
    let dim = dim.unwrap_or(8).max(1) as usize;
    let vector = vec![1.0 / (dim as f32).sqrt(); dim];
    let tokens: Vec<u64> = texts
        .iter()
        .map(|t| t.chars().count().div_ceil(4) as u64)
        .collect();
    let total: u64 = tokens.iter().sum();
    Json(if path.ends_with(":predict") {
        let predictions: Vec<Value> = tokens
            .iter()
            .map(|t| json!({ "embeddings": { "values": vector, "statistics": { "token_count": t, "truncated": false } } }))
            .collect();
        json!({ "predictions": predictions })
    } else if path.ends_with("/v2/embed") {
        json!({ "id": "fixture", "embeddings": { "float": vec![vector; texts.len()] }, "texts": texts,
                "meta": { "billed_units": { "input_tokens": total } } })
    } else {
        let embeddings: Vec<Value> = texts.iter().map(|_| json!({ "values": vector })).collect();
        json!({ "embeddings": embeddings, "usageMetadata": { "promptTokenCount": total } })
    })
    .into_response()
}
