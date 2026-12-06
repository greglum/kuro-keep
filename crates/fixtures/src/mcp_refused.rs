//! The `/dual-call` answer to a modern `tools/call`. A child module of `mcp.rs`, so it shares the
//! recorder, the hold helper and the revision constants.

use axum::{
    Json,
    http::{HeaderValue, StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use super::{MARKER, MODERN, REVISION, Recorder, Seen, held};

/// The answer of `/dual-call` to a modern `tools/call`, picked by its `text` argument:
/// `result-400` a complete result at `400`, `stray` a version refusal with a `null` id,
/// `misnamed` one whose `requested` is another version, `ok-200` a well-formed refusal at `200`,
/// `repeated-id` one that names another id first and this one last, `stream-refusal` a
/// well-formed refusal sent as an event stream, `two-types` one sent with two `Content-Type`
/// fields and `joined-type` one with both types in one field, `odd-supported` one whose
/// `supported` also lists a number,
/// and any other text a well-formed refusal at `400` listing [`REVISION`]. A text starting with
/// `held` is answered only once [`release`](super::release) has been called for each such call.
pub(super) async fn refused_call(rec: &Recorder, body: &Value) -> Response {
    let text = body["params"]["arguments"]["text"].as_str().unwrap_or_default();
    let (mut id, mut status) = (body["id"].clone(), StatusCode::BAD_REQUEST);
    let mut data = json!({ "supported": [REVISION], "requested": MODERN });
    match text {
        "result-400" => {
            let result = json!({ "content": [], "resultType": "complete" });
            return (
                status,
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
            )
                .into_response();
        }
        "repeated-id" => {
            let error = json!({ "code": -32022, "message": MARKER, "data": data });
            let raw = format!(r#"{{"jsonrpc":"2.0","id":999,"id":{id},"error":{error}}}"#);
            return (status, [(CONTENT_TYPE, "application/json")], raw).into_response();
        }
        "stream-refusal" => {
            let error = json!({ "code": -32022, "message": MARKER, "data": data });
            let refusal = json!({ "jsonrpc": "2.0", "id": id, "error": error });
            let stream = format!("data: {refusal}\n\n");
            return (status, [(CONTENT_TYPE, "text/event-stream")], stream).into_response();
        }
        "two-types" | "joined-type" => {
            let error = json!({ "code": -32022, "message": MARKER, "data": data });
            let raw = json!({ "jsonrpc": "2.0", "id": id, "error": error }).to_string();
            let mut resp = (status, raw).into_response();
            let headers = resp.headers_mut();
            if text == "two-types" {
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                headers.append(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
            } else {
                let both = "application/json; charset=utf-8, text/event-stream";
                headers.insert(CONTENT_TYPE, HeaderValue::from_static(both));
            }
            return resp;
        }
        "odd-supported" => data["supported"] = json!([REVISION, 7]),
        "stray" => id = Value::Null,
        "misnamed" => data["requested"] = json!(REVISION),
        "ok-200" => status = StatusCode::OK,
        t if t.starts_with("held") => {
            let waits = |s: &Seen| {
                s.path == "/dual-call"
                    && s.protocol.as_deref() == Some(MODERN)
                    && s.params["arguments"]["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("held"))
            };
            held(rec, waits).await;
        }
        _ => {}
    }
    let error = json!({ "code": -32022, "message": MARKER, "data": data });
    (
        status,
        Json(json!({ "jsonrpc": "2.0", "id": id, "error": error })),
    )
        .into_response()
}

/// Hold a `/dual-call` `initialize` sent after a modern `init-hold` call until
/// [`release`](super::release) has been called once for each such call.
pub(super) async fn held_initialize(rec: &Recorder) {
    let init_hold = |s: &Seen| {
        s.path == "/dual-call" && s.method == "tools/call" && s.params["arguments"]["text"] == "init-hold"
    };
    let all = rec.all();
    let last_call = all
        .iter()
        .rev()
        .find(|s| s.path == "/dual-call" && s.method == "tools/call");
    if last_call.is_some_and(init_hold) {
        held(rec, init_hold).await;
    }
}
