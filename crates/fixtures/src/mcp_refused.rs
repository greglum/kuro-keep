//! The `/dual-call` answer to a modern `tools/call`. A child module of `mcp.rs`, so it shares the
//! recorder, the hold helper and the revision constants.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use super::{MARKER, MODERN, REVISION, Recorder, Seen, held};

/// The answer of `/dual-call` to a modern `tools/call`, picked by its `text` argument:
/// `result-400` a complete result at `400`, `stray` a version refusal with a `null` id,
/// `misnamed` one whose `requested` is another version, `ok-200` a well-formed refusal at `200`,
/// and any other text a well-formed refusal at `400` listing [`REVISION`]. A text starting with
/// `held` is answered only once [`release`] has been called for each such call.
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
