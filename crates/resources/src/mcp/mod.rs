//! Governed Streamable HTTP MCP server (`POST /mcp`, MCP protocols 2025-03-26 and 2026-07-28).
//! Authenticates virtual API keys (`ApiKeyAuth`) and exposes only app+user+scope-authorized
//! tools, prompts, and sanitized resource metadata, plus approved and granted upstream MCP tools
//! (`upstream__*`, `upstream_call`).

mod model_tool;
pub(crate) mod repeated_keys;
pub(crate) mod schema_check;
pub mod tools;
mod upstream_call;
mod upstream_result;
mod upstream_tools;
mod wire;

use axum::{
    body::Bytes,
    extract::State as AxState,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult,
    api_key::{ApiKeyAuth, mcp_modern_headers},
    context::RequestCtx,
    id::is_valid_id,
};
use serde_json::{Map, Value, json};
use tools::RpcErr;
use wire::Era;

use crate::{
    app_api::{decode_revision, granted_resources},
    model::tools::{MAX_RAW_JSON_DEPTH, check_raw_json_body},
    prompts, search,
    state::State,
};

pub(crate) use wire::{
    HEADER_NAME, HEADER_PROTOCOL, LEGACY_VERSION as PROTOCOL_VERSION, MODERN_VERSION, encode_name,
};
pub(crate) const UPSTREAM_CALLS: usize = upstream_call::MAX_CONCURRENT;

/// The body as JSON, if it is JSON. Depth and reserved `$serde_json::` keys are refused before
/// `serde_json` reads it, as on the other JSON gateways. Structure is checked by the caller, so
/// valid JSON that is not a JSON-RPC request is `-32600`, not `-32700`. An envelope with a
/// repeated key is not read at all ([`repeated_keys`]).
fn parse_json(body: &[u8]) -> Result<Value, Unreadable> {
    let raw = check_raw_json_body(body, MAX_RAW_JSON_DEPTH).map_err(|_| Unreadable::NotJson)?;
    let req: Value = serde_json::from_str(raw).map_err(|_| Unreadable::NotJson)?;
    if req.is_object() && repeated_keys::has_repeated_key(raw) {
        return Err(Unreadable::RepeatedKey);
    }
    Ok(req)
}

enum Unreadable {
    NotJson,
    RepeatedKey,
}

/// A body the handler cannot read. Its era comes from the headers alone, because the body is
/// either not JSON or ambiguous. Legacy keeps the old parser's `-32700` with `id: null` for
/// both; modern omits the id, with `-32700` for bad JSON and `-32600` for a repeated key.
fn unreadable(headers: &HeaderMap, why: Unreadable) -> Response {
    let (era, code, message) = match (mcp_modern_headers(headers), why) {
        (false, _) => (Era::Legacy, -32700, "Parse error"),
        (true, Unreadable::NotJson) => (Era::Modern, -32700, "Parse error"),
        (true, Unreadable::RepeatedKey) => (Era::Modern, -32600, "Invalid Request"),
    };
    wire::err(
        era,
        None,
        RpcErr {
            code,
            message: message.into(),
        },
    )
}

/// A JSON-RPC id as MCP allows it: a string or an integer.
fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_i64() || id.is_u64()
}

fn invalid_request(era: Era, id: Option<Value>) -> Response {
    wire::err(
        era,
        id,
        RpcErr {
            code: -32600,
            message: "Invalid Request".into(),
        },
    )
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

/// `POST /mcp`: JSON-RPC 2.0 Streamable HTTP endpoint for governed agent access, serving the
/// legacy and modern wire formats ([`wire`]) over the same authorization and execution paths.
pub async fn handle(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    key: ApiKeyAuth,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let req = match parse_json(&body) {
        Ok(req) => req,
        Err(why) => return unreadable(&headers, why),
    };
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    let era = wire::classify(&headers, &params);
    // Legacy keeps its id handling: any id is echoed and `null` counts as absent. Modern ids
    // must be a string or an integer; only an absent id marks a notification.
    let raw_id = req.get("id");
    let id_ok = match (era, raw_id) {
        (Era::Legacy, _) | (Era::Modern, None) => true,
        (Era::Modern, Some(id)) => valid_id(id),
    };
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    if req.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_empty() || !id_ok {
        let id = raw_id.filter(|id| era == Era::Legacy || valid_id(id));
        return invalid_request(era, id.cloned());
    }
    // `initialize` is exempt: the header is required only after it, and a newer client must be
    // able to negotiate down to `2025-03-26` there.
    if era == Era::Legacy
        && method != "initialize"
        && let Err(refusal) = wire::check_legacy(&headers)
    {
        return refusal.into_response(Era::Legacy, raw_id.cloned());
    }
    let id = raw_id.filter(|id| !id.is_null()).cloned();
    let notification = match era {
        Era::Legacy => id.is_none() || method.starts_with("notifications/"),
        Era::Modern => id.is_none(),
    };
    if notification {
        let version = match era {
            Era::Legacy => PROTOCOL_VERSION,
            Era::Modern => wire::MODERN_VERSION,
        };
        return (StatusCode::ACCEPTED, [(HEADER_PROTOCOL, version)]).into_response();
    }
    let id = id.unwrap_or(Value::Null);
    if era == Era::Modern
        && let Err(refusal) = wire::check_modern(&headers, method, &params)
    {
        return refusal.into_response(Era::Modern, Some(id));
    }

    let outcome = match (era, method) {
        (Era::Legacy, "initialize") => Some(Ok(wire::legacy_initialize())),
        (Era::Legacy, "ping") => Some(Ok(json!({}))),
        (Era::Modern, "server/discover") => Some(Ok(wire::discover())),
        (_, method) => dispatch(&state, &ctx, &key, method, &params).await,
    };
    match outcome {
        Some(Ok(result)) => wire::ok(era, id, method, result),
        Some(Err(e)) => wire::err(era, Some(id), e),
        None => {
            let message = match era {
                Era::Legacy => format!("Method not found: {method}"),
                Era::Modern => "Method not found".into(),
            };
            wire::err(
                era,
                Some(id),
                RpcErr {
                    code: -32601,
                    message,
                },
            )
        }
    }
}

/// Run one governed business method for an app-bound key. `None` when the method is not one.
async fn dispatch(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    method: &str,
    params: &Value,
) -> Option<Result<Value, RpcErr>> {
    if !matches!(
        method,
        "tools/list" | "tools/call" | "prompts/list" | "prompts/get" | "resources/list" | "resources/read"
    ) {
        return None;
    }
    match has_current_app_access(state, key.principal.id, &key.app_id).await {
        Ok(true) => {}
        Ok(false) => {
            return Some(Err(RpcErr::forbidden(
                "You do not have access to this application.",
            )));
        }
        Err(e) => return Some(Err(api_to_rpc(e))),
    }
    Some(match method {
        "tools/list" => {
            let cursor = match params.get("cursor") {
                None | Some(Value::Null) => None,
                Some(Value::String(c)) => Some(c.as_str()),
                Some(_) => return Some(Err(RpcErr::invalid_params("Invalid cursor."))),
            };
            match tools::list_tools(state, key, cursor).await {
                Ok((list, None)) => Ok(json!({ "tools": list })),
                Ok((list, Some(next))) => Ok(json!({ "tools": list, "nextCursor": next })),
                Err(e) => Err(api_to_rpc(e)),
            }
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return Some(Err(RpcErr::invalid_params("params.name is required.")));
            };
            let args = match params.get("arguments") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(m)) => m.clone(),
                Some(_) => {
                    return Some(Err(RpcErr::invalid_params("params.arguments must be an object.")));
                }
            };
            tools::call_tool(state, ctx, key, name, args).await
        }
        "prompts/list" => list_prompts(state, &key.app_id)
            .await
            .map(|list| json!({ "prompts": list }))
            .map_err(api_to_rpc),
        "prompts/get" => get_prompt(state, &key.app_id, params).await,
        "resources/list" => list_resources(state, key)
            .await
            .map(|list| json!({ "resources": list }))
            .map_err(api_to_rpc),
        _ => read_resource(state, key, params).await,
    })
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
    let Some(path) = uri.strip_prefix("kurokeep://") else {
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
