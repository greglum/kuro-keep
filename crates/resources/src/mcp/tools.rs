//! Governed MCP tool discovery and execution (`sql__*`, `search__*`, `model__*`, and upstream
//! tools as `upstream__*` through `upstream_call`).

use std::collections::{HashMap, HashSet};

use kernel::{
    ApiError, ApiResult, Code, api_key::ApiKeyAuth, authz::Operation, context::RequestCtx, id::is_valid_id,
};
use serde_json::{Map, Value, json};

use crate::{
    app_api::{GrantedResource, decode_revision, granted_resources, run_sql},
    config::{ParamType, ResourceConfig, SqlOperation},
    requests::{self, Ask, OpenRow},
    search,
    state::State,
    telemetry::record::SpanScope,
};

#[derive(Debug)]
pub(crate) struct RpcErr {
    pub code: i64,
    pub message: String,
}

impl RpcErr {
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: msg.into(),
        }
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            code: -32002,
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: msg.into(),
        }
    }
}

fn has_op(row: &GrantedResource, op: Operation) -> bool {
    row.operations.iter().any(|o| o == op.as_str())
}

fn sql_input_schema(op: &SqlOperation) -> Value {
    let mut props = Map::new();
    let mut required = Vec::new();
    for p in &op.params {
        let ty = match p.ty {
            ParamType::Text | ParamType::Date => "string",
            ParamType::Int => "integer",
            ParamType::Bool => "boolean",
        };
        let mut schema = json!({ "type": ty });
        if p.ty == ParamType::Date
            && let Some(obj) = schema.as_object_mut()
        {
            obj.insert("format".into(), Value::String("date".into()));
        }
        if let Some(len) = p.max_len
            && let Some(obj) = schema.as_object_mut()
        {
            obj.insert("maxLength".into(), json!(len));
        }
        if let Some(min) = p.min
            && let Some(obj) = schema.as_object_mut()
        {
            obj.insert("minimum".into(), json!(min));
        }
        if let Some(max) = p.max
            && let Some(obj) = schema.as_object_mut()
        {
            obj.insert("maximum".into(), json!(max));
        }
        props.insert(p.name.clone(), schema);
        if p.required {
            required.push(Value::String(p.name.clone()));
        }
    }
    json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

pub(super) fn tool_result(text: String, structured: Value, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
        "isError": is_error,
    })
}

pub(super) fn api_err_to_tool_or_rpc(err: ApiError) -> Result<Value, RpcErr> {
    match err.code {
        Code::Forbidden | Code::AppContextMismatch | Code::CsrfFailed => Err(RpcErr::forbidden(
            err.message.unwrap_or_else(|| "Access denied.".into()),
        )),
        Code::NotFound => Err(RpcErr::invalid_params(
            err.message
                .unwrap_or_else(|| "Resource or operation not found.".into()),
        )),
        _ => {
            let msg = err.message.unwrap_or_else(|| err.code.as_str().to_owned());
            Ok(tool_result(
                msg.clone(),
                json!({ "error": { "code": err.code.as_str(), "message": msg } }),
                true,
            ))
        }
    }
}

/// Enumerate MCP tools visible to `key` under its three-way app/user grants and token scopes: the
/// governed tools and the first page of upstream tools, or with `cursor` the next upstream page.
/// Answers the cursor of the page after, if any.
pub(crate) async fn list_tools(
    state: &State,
    key: &ApiKeyAuth,
    cursor: Option<&str>,
) -> ApiResult<(Vec<Value>, Option<String>)> {
    if cursor.is_some_and(|c| !super::upstream_tools::valid_cursor(c)) {
        return Err(ApiError::validation("Invalid cursor."));
    }
    let mut conn = state.kernel.db.acquire().await?;
    let rows = match cursor {
        None => granted_resources(&mut conn, &key.app_id, key.principal.id).await?,
        Some(_) => Vec::new(),
    };
    let max_k = state.kernel.config.limits.vector_max_matches;
    let max_out = state.kernel.config.limits.model_max_output_tokens;
    let mut tools = Vec::new();

    for mut row in rows {
        match row.kind.as_str() {
            "sql" if key.allows(Operation::SqlQuery) && has_op(&row, Operation::SqlQuery) => {
                if let Some(ResourceConfig::Sql(cfg)) = decode_revision(&mut conn, &mut row).await? {
                    for op in &cfg.operations {
                        let desc = op.description.clone().unwrap_or_else(|| {
                            format!(
                                "Run read-only SQL operation '{}' on {}",
                                op.name, row.display_name
                            )
                        });
                        tools.push(json!({
                            "name": format!("sql__{}__{}", row.id, op.name),
                            "description": desc,
                            "inputSchema": sql_input_schema(op),
                        }));
                    }
                }
            }
            "vector"
                if (key.allows(Operation::SearchQuery) && has_op(&row, Operation::SearchQuery))
                    || (key.allows(Operation::VectorSearch) && has_op(&row, Operation::VectorSearch)) =>
            {
                if let Some(cfg) = decode_revision(&mut conn, &mut row).await? {
                    let corpora =
                        search::view::corpora(state, &row.id, row.revision, &cfg, &row.corpora).await;
                    let names: Vec<String> = corpora
                        .iter()
                        .filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(str::to_owned))
                        .collect();
                    let corpus_desc = if names.is_empty() {
                        "Corpus identifier.".to_owned()
                    } else {
                        format!("Corpus identifier (granted: {}).", names.join(", "))
                    };
                    tools.push(json!({
                        "name": format!("search__{}", row.id),
                        "description": format!("Governed semantic and metadata search on {}.", row.display_name),
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "corpus": { "type": "string", "description": corpus_desc },
                                "query": { "type": "string", "minLength": 1, "description": "Search query text." },
                                "k": { "type": "integer", "minimum": 1, "maximum": max_k, "description": "Maximum chunks to return." },
                            },
                            "required": ["corpus", "query"],
                            "additionalProperties": false,
                        },
                    }));
                }
            }
            "model" if key.allows(Operation::ModelGenerate) && has_op(&row, Operation::ModelGenerate) => {
                tools.push(json!({
                    "name": format!("model__{}", row.id),
                    "description": format!("Generate a governed text completion using {}.", row.display_name),
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "prompt": { "type": "string", "minLength": 1, "description": "User prompt." },
                            "system": { "type": "string", "description": "Optional system instruction." },
                            "max_tokens": { "type": "integer", "minimum": 1, "maximum": max_out, "description": "Maximum completion tokens." },
                        },
                        "required": ["prompt"],
                        "additionalProperties": false,
                    },
                }));
            }
            _ => {}
        }
    }
    let mut next = None;
    if key.allows(Operation::McpCall) {
        let (pinned, after) = super::upstream_tools::page(&mut conn, key, cursor).await?;
        tools.extend(pinned.iter().map(super::upstream_tools::Pinned::listed));
        next = after;
    }
    Ok((tools, next))
}

/// Dispatch an MCP `tools/call` through the middleware's governed SQL, search, or model pipeline.
pub(crate) async fn call_tool(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    name: &str,
    args: Map<String, Value>,
) -> Result<Value, RpcErr> {
    let start_ns = crate::telemetry::Telemetry::now_unix_nano();
    let tool_trace = ctx.trace.child();
    let inner_ctx = RequestCtx {
        trace: tool_trace.clone(),
        ..ctx.clone()
    };
    let (resource_id, res) = if let Some(rest) = name.strip_prefix("sql__") {
        let Some((resource, op)) = rest.split_once("__") else {
            return Err(RpcErr::invalid_params("Invalid SQL tool name."));
        };
        if !is_valid_id(resource) || !crate::config::is_ident(op) {
            return Err(RpcErr::invalid_params("Invalid SQL tool target."));
        }
        (
            resource,
            call_sql_tool(state, &inner_ctx, key, resource, op, args).await,
        )
    } else if let Some(resource) = name.strip_prefix("search__") {
        if !is_valid_id(resource) {
            return Err(RpcErr::invalid_params("Invalid search resource id."));
        }
        (
            resource,
            call_search_tool(state, &inner_ctx, key, resource, args).await,
        )
    } else if let Some(resource) = name.strip_prefix("model__") {
        if !is_valid_id(resource) {
            return Err(RpcErr::invalid_params("Invalid model resource id."));
        }
        (
            resource,
            super::model_tool::call_model_tool(state, &inner_ctx, key, resource, args).await,
        )
    } else if name.starts_with(super::upstream_tools::PREFIX) {
        (
            "mcp_upstream",
            super::upstream_call::call(state, &inner_ctx, key, name, args).await,
        )
    } else {
        return Err(RpcErr::invalid_params("Unknown MCP tool."));
    };
    let err_code = match &res {
        Ok(v) if v.get("isError").and_then(Value::as_bool) == Some(true) => Some("tool_error"),
        Ok(_) => None,
        Err(_) => Some("rpc_error"),
    };
    state.telemetry.record_tool(
        SpanScope {
            trace: &tool_trace,
            app_id: &key.app_id,
            resource_id,
            request_id: ctx.id,
            start_unix_nano: start_ns,
        },
        name,
        err_code,
    );
    res
}

async fn call_sql_tool(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    resource: &str,
    operation: &str,
    args: Map<String, Value>,
) -> Result<Value, RpcErr> {
    if !key.allows(Operation::SqlQuery) {
        return Err(RpcErr::forbidden("This API key lacks the sql.query scope."));
    }
    let ask = Ask::for_api_key(ctx, key, resource, Operation::SqlQuery);
    let admitted = match requests::admit(&state.kernel.db, &state.metrics, &ask).await {
        Ok(a) => a,
        Err(e) => return api_err_to_tool_or_rpc(e),
    };
    let row = OpenRow::new(state, ctx.id);
    let result = run_sql(state, ctx, &admitted, operation, &args).await;
    row.finish(result.as_ref().map_or_else(|e| e.code.as_str(), |_| "ok"))
        .await;
    match result {
        Ok(out) => {
            let structured = json!({
                "request_id": ctx.id,
                "columns": out.columns,
                "rows": out.rows,
                "truncated": out.truncated,
            });
            let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| "{}".into());
            Ok(tool_result(text, structured, false))
        }
        Err(e) => api_err_to_tool_or_rpc(e),
    }
}

async fn pick_search_op(state: &State, key: &ApiKeyAuth, resource: &str) -> Result<Operation, RpcErr> {
    let allows_search = key.allows(Operation::SearchQuery);
    let allows_vector = key.allows(Operation::VectorSearch);
    if !allows_search && !allows_vector {
        return Err(RpcErr::forbidden(
            "This API key lacks search.query or vector.search scope.",
        ));
    }
    let mut conn = state.kernel.db.acquire().await.map_err(|e| {
        tracing::warn!(error = %e, "MCP database acquire failed");
        RpcErr::internal("Database temporarily unavailable.")
    })?;
    let granted = granted_resources(&mut conn, &key.app_id, key.principal.id)
        .await
        .map_err(|e| RpcErr::internal(e.message.unwrap_or_else(|| "grant lookup failed".into())))?;
    let ops: HashSet<&str> = granted
        .iter()
        .find(|r| r.id == resource && r.kind == "vector")
        .map(|r| r.operations.iter().map(String::as_str).collect())
        .unwrap_or_default();
    if allows_search && ops.contains(Operation::SearchQuery.as_str()) {
        Ok(Operation::SearchQuery)
    } else if allows_vector && ops.contains(Operation::VectorSearch.as_str()) {
        Ok(Operation::VectorSearch)
    } else if allows_search {
        Ok(Operation::SearchQuery)
    } else {
        Ok(Operation::VectorSearch)
    }
}

async fn call_search_tool(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    resource: &str,
    args: Map<String, Value>,
) -> Result<Value, RpcErr> {
    let op = pick_search_op(state, key, resource).await?;
    let corpus = args
        .get("corpus")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcErr::invalid_params("corpus is required."))?
        .to_owned();
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| RpcErr::invalid_params("query is required."))?
        .to_owned();
    let k = match args.get("k") {
        None => 5u32,
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n >= 1 && *n <= state.kernel.config.limits.vector_max_matches)
            .ok_or_else(|| RpcErr::invalid_params("k must be within configured bounds."))?,
    };
    let ask = Ask::for_api_key(ctx, key, resource, op);
    match search::run_mcp_query(state, &ask, corpus, query, k, Vec::new()).await {
        Ok(structured) => {
            let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| "{}".into());
            Ok(tool_result(text, structured, false))
        }
        Err(e) => api_err_to_tool_or_rpc(e),
    }
}

pub(crate) fn resource_scope_allows(kind: &str, ops: &[String], key: &ApiKeyAuth) -> bool {
    let has = |op: Operation| ops.iter().any(|o| o == op.as_str()) && key.allows(op);
    match kind {
        "sql" => has(Operation::SqlQuery),
        "vector" => has(Operation::SearchQuery) || has(Operation::VectorSearch),
        "model" => has(Operation::ModelGenerate) || has(Operation::ModelEmbed),
        _ => false,
    }
}

pub(crate) fn corpus_scope_allows(ops: &[String], key: &ApiKeyAuth) -> bool {
    let has = |op: Operation| ops.iter().any(|o| o == op.as_str()) && key.allows(op);
    has(Operation::SearchQuery) || has(Operation::VectorSearch)
}

pub(crate) fn sql_ops_summary(cfg: &ResourceConfig) -> Vec<HashMap<&'static str, Value>> {
    match cfg {
        ResourceConfig::Sql(s) => s
            .operations
            .iter()
            .map(|o| {
                let mut m = HashMap::new();
                m.insert("name", Value::String(o.name.clone()));
                m.insert(
                    "description",
                    o.description.clone().map_or(Value::Null, Value::String),
                );
                m
            })
            .collect(),
        _ => Vec::new(),
    }
}
