//! Deterministic upstream MCP server (Streamable HTTP) for development and tests.
//!
//! Every `POST` is recorded. The path selects the behavior; all but `/redirect` and `/oversize`
//! answer `initialize` normally:
//! `/pages` two tools on two pages, the first as an event stream, and only with the session and
//! revision it agreed; `/redirect` `307` to `/pages`; `/oversize` an endless JSON body; `/slow` a
//! list that sends a space every 50 ms; `/cycle` cursors that repeat; `/bad-cursor` a cursor that
//! is a number; `/endless` a new cursor each time; `/many` 201 tools; `/long` a 9,000-byte
//! description; `/old` revision `2024-11-05`; `/rpc-error` an error that repeats the request's
//! `authorization`; `/echo` a tool description that repeats it. Failures also carry [`MARKER`].
//!
//! This file is also compiled into the server and resources tests (`#[path]`), so it uses only
//! dependencies they have: axum, tokio, futures, serde_json.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::serve;

pub const MARKER: &str = "upstream-payload-marker-91c4";
const SESSION: &str = "fixture-session-1";
const REVISION: &str = "2025-11-25";

/// One request as it arrived. Read by the tests, not the binary.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Seen {
    pub path: String,
    pub method: String,
    pub authorization: Option<String>,
}

pub type Recorder = serve::Recorder<Seen>;

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned)
}

/// Serve on `addr` (port 0 for ephemeral). Returns the bound address and the recorder.
pub async fn spawn(addr: SocketAddr) -> Result<(SocketAddr, Arc<Recorder>), String> {
    let rec = Arc::new(Recorder::default());
    let app = Router::new()
        .route("/{case}", post(answer))
        .with_state(rec.clone());
    Ok((serve::serve(addr, app).await?, rec))
}

/// `fixtures mcp --listen 127.0.0.1:9096`
pub async fn run(args: &[String]) -> Result<(), String> {
    let (bound, _) = spawn(serve::addr(args, "--listen", "127.0.0.1:9096")?).await?;
    eprintln!("MCP fixture listening on http://{bound}");
    serve::forever().await
}

fn tool(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": {} },
        "_meta": { "note": MARKER },
    })
}

/// A body that never ends: `chunk` again after each `wait`.
fn endless(chunk: Bytes, wait: Duration) -> Response {
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        while tx.send(chunk.clone()).await.is_ok() {
            tokio::time::sleep(wait).await;
        }
    });
    serve::stream("application/json", rx)
}

async fn answer(
    State(rec): State<Arc<Recorder>>,
    Path(case): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let method = body["method"].as_str().unwrap_or_default();
    let authorization = header(&headers, "authorization");
    rec.push(Seen {
        path: format!("/{case}"),
        method: method.to_owned(),
        authorization: authorization.clone(),
    });
    let caller = authorization.unwrap_or_default();
    let ok = |result: Value| json!({ "jsonrpc": "2.0", "id": body["id"], "result": result });
    match (case.as_str(), method) {
        ("redirect", _) => {
            let to = [("location", "/pages")];
            return (StatusCode::TEMPORARY_REDIRECT, to, MARKER).into_response();
        }
        ("oversize", _) => return endless(Bytes::from(MARKER.repeat(1024)), Duration::ZERO),
        (_, "initialize") => {
            let revision = if case == "old" { "2024-11-05" } else { REVISION };
            let result = json!({
                "protocolVersion": revision,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": MARKER, "version": "1" },
            });
            return ([("mcp-session-id", SESSION)], Json(ok(result))).into_response();
        }
        _ => {}
    }
    let agreed = header(&headers, "mcp-session-id").as_deref() == Some(SESSION)
        && header(&headers, "mcp-protocol-version").as_deref() == Some(REVISION);
    if !agreed {
        return (StatusCode::BAD_REQUEST, MARKER).into_response();
    }
    if method == "notifications/initialized" {
        return StatusCode::ACCEPTED.into_response();
    }
    let cursor = body["params"]["cursor"].as_str();
    let page = |next: Value| ok(json!({ "tools": [], "nextCursor": next }));
    let list = match (case.as_str(), cursor) {
        ("pages", None) => {
            let first = ok(json!({ "tools": [tool("alpha", "First")], "nextCursor": "p2" }));
            let note = json!({ "jsonrpc": "2.0", "method": "notifications/message", "params": {} });
            let stream =
                format!("id: 1\ndata: \n\nevent: message\ndata: {note}\n\nid: 2\r\ndata: {first}\r\n\r\n");
            return ([("content-type", "text/event-stream")], stream).into_response();
        }
        ("pages", Some("p2")) => ok(json!({ "tools": [tool("beta", "Second")] })),
        ("slow", _) => return endless(Bytes::from_static(b" "), Duration::from_millis(50)),
        ("cycle", Some("a")) => page(json!("b")),
        ("cycle", _) => page(json!("a")),
        ("bad-cursor", _) => page(json!(7)),
        ("endless", c) => page(json!(format!("{}x", c.unwrap_or_default()))),
        ("many", _) => {
            let tools: Vec<_> = (0..201).map(|n| tool(&format!("t{n}"), "x")).collect();
            ok(json!({ "tools": tools }))
        }
        ("long", _) => ok(json!({ "tools": [tool("long", &"d".repeat(9_000))] })),
        ("echo", _) => ok(json!({ "tools": [tool("echo", &caller)] })),
        ("rpc-error", _) => json!({
            "jsonrpc": "2.0", "id": body["id"],
            "error": { "code": -32000, "message": format!("{MARKER} {caller}") },
        }),
        _ => return (StatusCode::NOT_FOUND, MARKER).into_response(),
    };
    Json(list).into_response()
}
