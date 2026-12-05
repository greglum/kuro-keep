//! Governed Streamable HTTP MCP server (`POST /mcp`, MCP protocol 2025-03-26).
//! Authenticates virtual API keys (`ApiKeyAuth`) and exposes only app+user+scope-authorized
//! tools, prompts, and sanitized resource metadata, plus approved and granted upstream MCP tools
//! (`upstream__*`, `upstream_call`).

mod model_tool;
pub(crate) mod schema_check;
pub mod tools;
mod upstream_call;
mod upstream_result;
mod upstream_tools;

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use kernel::{ApiError, ApiResult, api_key::ApiKeyAuth, context::RequestCtx, id::is_valid_id};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tools::RpcErr;

use crate::{
    app_api::{decode_revision, granted_resources},
    model::tools::{MAX_RAW_JSON_DEPTH, check_raw_json_body},
    prompts, search,
    state::State,
};

pub(crate) const PROTOCOL_VERSION: &str = "2025-03-26";
pub(crate) const UPSTREAM_CALLS: usize = upstream_call::MAX_CONCURRENT;
pub(crate) const HEADER_PROTOCOL: &str = "mcp-protocol-version";

#[derive(Deserialize)]
struct RpcRequest {
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

/// The request, if the body is one. Depth and reserved `$serde_json::` keys are refused before
/// `serde_json` reads it, as on the other JSON gateways.
fn parse_request(body: &[u8]) -> Option<RpcRequest> {
    let raw = check_raw_json_body(body, MAX_RAW_JSON_DEPTH).ok()?;
    serde_json::from_str(raw).ok()
}

fn rpc_ok(id: Value, result: Value) -> Response {
    (
        StatusCode::OK,
        [(HEADER_PROTOCOL, PROTOCOL_VERSION)],
        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
    )
        .into_response()
}

fn rpc_err(id: Value, err: RpcErr) -> Response {
    (
        StatusCode::OK,
        [(HEADER_PROTOCOL, PROTOCOL_VERSION)],
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": err.code, "message": err.message },
        })),
    )
        .into_response()
}

fn api_to_rpc(e: ApiError) -> RpcErr {
    match e.code {
        kernel::Code::Forbidden | kernel::Code::AppContextMismatch => {
            RpcErr::forbidden(e.message.unwrap_or_else(|| "Access denied.".into()))
        }
        kernel::Code::ValidationFailed | kernel::Code::NotFound => {
            RpcErr::invalid_params(e.message.unwrap_or_else(|| "Invalid request.".into()))
        }
        _ => RpcErr::internal(e.message.unwrap_or_else(|| "Internal server error.".into())),
    }
}

/// `POST /mcp`: JSON-RPC 2.0 Streamable HTTP endpoint for governed agent access.
pub async fn handle(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    key: ApiKeyAuth,
    body: Bytes,
) -> Response {
    let req = match parse_request(&body) {
        Some(r) => r,
        None => {
            return rpc_err(
                Value::Null,
                RpcErr {
                    code: -32700,
                    message: "Parse error".into(),
                },
            );
        }
    };
    if req.jsonrpc != "2.0" || req.method.is_empty() {
        return rpc_err(
            req.id.unwrap_or(Value::Null),
            RpcErr {
                code: -32600,
                message: "Invalid Request".into(),
            },
        );
    }

    if req.id.is_none() || req.method.starts_with("notifications/") {
        return (StatusCode::ACCEPTED, [(HEADER_PROTOCOL, PROTOCOL_VERSION)]).into_response();
    }
    let id = req.id.unwrap_or(Value::Null);

    match req.method.as_str() {
        "initialize" => rpc_ok(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "prompts": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                },
                "serverInfo": {
                    "name": "kurokeep",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            }),
        ),
        "ping" => rpc_ok(id, json!({})),
        method @ ("tools/list" | "tools/call" | "prompts/list" | "prompts/get" | "resources/list"
        | "resources/read") => {
            match has_current_app_access(&state, key.principal.id, &key.app_id).await {
                Ok(true) => {}
                Ok(false) => {
                    return rpc_err(
                        id,
                        RpcErr::forbidden("You do not have access to this application."),
                    );
                }
                Err(e) => return rpc_err(id, api_to_rpc(e)),
            }
            match method {
                "tools/list" => {
                    let cursor = match req.params.get("cursor") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(c)) => Some(c.as_str()),
                        Some(_) => return rpc_err(id, RpcErr::invalid_params("Invalid cursor.")),
                    };
                    match tools::list_tools(&state, &key, cursor).await {
                        Ok((list, None)) => rpc_ok(id, json!({ "tools": list })),
                        Ok((list, Some(next))) => rpc_ok(id, json!({ "tools": list, "nextCursor": next })),
                        Err(e) => rpc_err(id, api_to_rpc(e)),
                    }
                }
                "tools/call" => {
                    let Some(name) = req.params.get("name").and_then(|v| v.as_str()) else {
                        return rpc_err(id, RpcErr::invalid_params("params.name is required."));
                    };
                    let args = match req.params.get("arguments") {
                        None | Some(Value::Null) => Map::new(),
                        Some(Value::Object(m)) => m.clone(),
                        Some(_) => {
                            return rpc_err(
                                id,
                                RpcErr::invalid_params("params.arguments must be an object."),
                            );
                        }
                    };
                    match tools::call_tool(&state, &ctx, &key, name, args).await {
                        Ok(res) => rpc_ok(id, res),
                        Err(e) => rpc_err(id, e),
                    }
                }
                "prompts/list" => match list_prompts(&state, &key.app_id).await {
                    Ok(list) => rpc_ok(id, json!({ "prompts": list })),
                    Err(e) => rpc_err(id, api_to_rpc(e)),
                },
                "prompts/get" => match get_prompt(&state, &key.app_id, &req.params).await {
                    Ok(res) => rpc_ok(id, res),
                    Err(e) => rpc_err(id, e),
                },
                "resources/list" => match list_resources(&state, &key).await {
                    Ok(list) => rpc_ok(id, json!({ "resources": list })),
                    Err(e) => rpc_err(id, api_to_rpc(e)),
                },
                "resources/read" => match read_resource(&state, &key, &req.params).await {
                    Ok(res) => rpc_ok(id, res),
                    Err(e) => rpc_err(id, e),
                },
                _ => unreachable!(),
            }
        }
        _ => rpc_err(
            id,
            RpcErr {
                code: -32601,
                message: format!("Method not found: {}", req.method),
            },
        ),
    }
}

async fn has_current_app_access(state: &State, principal_id: uuid::Uuid, app_id: &str) -> ApiResult<bool> {
    let mut conn = state.kernel.db.acquire().await?;
    kernel::authz::has_app_access(&mut conn, principal_id, app_id).await
}

async fn list_prompts(state: &State, app_id: &str) -> ApiResult<Vec<Value>> {
    let rows = prompts::runtime::list_enabled_prompts(&state.kernel.db, app_id, None).await?;

    Ok(rows
        .into_iter()
        .map(|row| {
            let args: Vec<Value> = row
                .variables
                .0
                .into_iter()
                .map(|v| {
                    json!({
                        "name": v.name,
                        "description": v.description.unwrap_or_default(),
                        "required": v.required,
                    })
                })
                .collect();
            json!({
                "name": row.id,
                "title": row.display_name,
                "description": row.description,
                "arguments": args,
            })
        })
        .collect())
}

async fn get_prompt(state: &State, app_id: &str, params: &Value) -> Result<Value, RpcErr> {
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| RpcErr::invalid_params("params.name is required."))?;
    let vars = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(RpcErr::invalid_params("params.arguments must be an object.")),
    };
    let max_chars = state.kernel.config.limits.model_max_input_chars;
    let rendered =
        prompts::runtime::load_and_render(&state.kernel.db, Some(app_id), name, None, &vars, max_chars)
            .await
            .map_err(api_to_rpc)?;

    let mut messages = Vec::new();
    if let Some(sys) = rendered.system {
        messages.push(json!({
            "role": "user",
            "content": { "type": "text", "text": format!("System instruction:\n{sys}") },
        }));
    }
    if let Some(usr) = rendered.user {
        messages.push(json!({
            "role": "user",
            "content": { "type": "text", "text": usr },
        }));
    }
    Ok(json!({
        "description": format!("Prompt {} v{}", rendered.prompt_id, rendered.version),
        "messages": messages,
    }))
}

async fn list_resources(state: &State, key: &ApiKeyAuth) -> ApiResult<Vec<Value>> {
    let mut conn = state.kernel.db.acquire().await?;
    let rows = granted_resources(&mut conn, &key.app_id, key.principal.id).await?;
    let mut out = Vec::new();

    for mut row in rows {
        if !tools::resource_scope_allows(&row.kind, &row.operations, key) {
            continue;
        }
        out.push(json!({
            "uri": format!("kurokeep://{}/{}", row.kind, row.id),
            "name": row.display_name,
            "description": format!("Governed {} resource ({})", row.kind, row.operations.join(", ")),
            "mimeType": "application/json",
        }));
        if row.kind == "vector"
            && tools::corpus_scope_allows(&row.operations, key)
            && !row.corpora.is_empty()
            && let Some(cfg) = decode_revision(&mut conn, &mut row).await?
        {
            for corpus in search::view::corpora(state, &row.id, row.revision, &cfg, &row.corpora).await {
                if let Some(cid) = corpus.get("id").and_then(|v| v.as_str()) {
                    let cname = corpus.get("name").and_then(|v| v.as_str()).unwrap_or(cid);
                    out.push(json!({
                        "uri": format!("kurokeep://corpus/{}/{}", row.id, cid),
                        "name": cname,
                        "description": format!("Governed search corpus on {}", row.display_name),
                        "mimeType": "application/json",
                    }));
                }
            }
        }
    }
    Ok(out)
}

async fn read_resource(state: &State, key: &ApiKeyAuth, params: &Value) -> Result<Value, RpcErr> {
    let uri = params
        .get("uri")
        .and_then(|v| v.as_str())
        .ok_or_else(|| RpcErr::invalid_params("params.uri is required."))?;
    let Some(path) = uri
        .strip_prefix("kurokeep://")
        .or_else(|| uri.strip_prefix("kurogate://"))
    else {
        return Err(RpcErr::invalid_params("URI must use kurokeep:// scheme."));
    };
    let parts: Vec<&str> = path.split('/').collect();

    let mut conn = state.kernel.db.acquire().await.map_err(|e| {
        tracing::warn!(error = %e, "MCP database acquire failed");
        RpcErr::internal("Database temporarily unavailable.")
    })?;
    let rows = granted_resources(&mut conn, &key.app_id, key.principal.id)
        .await
        .map_err(api_to_rpc)?;

    match parts.as_slice() {
        [kind, id] if is_valid_id(id) && matches!(*kind, "sql" | "vector" | "model") => {
            let mut row = rows
                .into_iter()
                .find(|r| r.id == *id && r.kind == *kind)
                .ok_or_else(|| RpcErr::forbidden("Resource not granted or not found."))?;
            if !tools::resource_scope_allows(&row.kind, &row.operations, key) {
                return Err(RpcErr::forbidden("API key scope does not allow this resource."));
            }
            let ops = row.operations.clone();
            let mut meta = json!({
                "id": row.id,
                "kind": row.kind,
                "display_name": row.display_name,
                "operations": ops,
            });
            if *kind == "sql"
                && let Some(cfg) = decode_revision(&mut conn, &mut row).await.map_err(api_to_rpc)?
            {
                meta["sql_operations"] = json!(tools::sql_ops_summary(&cfg));
            }
            let text = serde_json::to_string_pretty(&meta).unwrap_or_else(|_| "{}".into());
            Ok(json!({
                "contents": [{ "uri": uri, "mimeType": "application/json", "text": text }]
            }))
        }
        ["corpus", res_id, corpus_id] if is_valid_id(res_id) && !corpus_id.is_empty() => {
            let mut row = rows
                .into_iter()
                .find(|r| r.id == *res_id && r.kind == "vector")
                .ok_or_else(|| RpcErr::forbidden("Vector resource not granted or not found."))?;
            if !tools::corpus_scope_allows(&row.operations, key) {
                return Err(RpcErr::forbidden(
                    "API key scope does not allow search resources.",
                ));
            }
            if !row.corpora.iter().any(|c| c == corpus_id) {
                return Err(RpcErr::forbidden("Corpus not granted to this caller."));
            }
            let cfg = decode_revision(&mut conn, &mut row)
                .await
                .map_err(api_to_rpc)?
                .ok_or_else(|| RpcErr::invalid_params("Vector configuration unavailable."))?;
            let list =
                search::view::corpora(state, &row.id, row.revision, &cfg, &[(*corpus_id).to_owned()]).await;
            let meta = list
                .into_iter()
                .next()
                .unwrap_or_else(|| json!({ "id": corpus_id, "name": corpus_id }));
            let text = serde_json::to_string_pretty(&meta).unwrap_or_else(|_| "{}".into());
            Ok(json!({
                "contents": [{ "uri": uri, "mimeType": "application/json", "text": text }]
            }))
        }
        _ => Err(RpcErr::invalid_params("Unsupported kurokeep:// resource URI.")),
    }
}
