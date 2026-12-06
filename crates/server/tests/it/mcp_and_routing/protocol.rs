use axum::http::{Method, StatusCode};
use serde_json::json;
use sqlx::types::Uuid;

use crate::mcp_support::Harness;

pub(super) async fn assert_mcp_protocol(h: &Harness, key_full_id: &str, tok_full: String, tok_gen: String) {
    // 2. Governed Streamable HTTP MCP endpoint (/mcp) auth and protocol lifecycle.
    let (s, _, b) = h
        .bearer(
            Method::POST,
            &h.app_host,
            "/mcp",
            None,
            Some(json!({"jsonrpc":"2.0","id":1,"method":"initialize"})),
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let v: serde_json::Value = serde_json::from_slice(&b).expect("mcp jsonrpc error");
    assert_eq!(v["jsonrpc"], "2.0");
    assert_eq!(v["error"]["code"], -32001);
    assert_eq!(v["error"]["data"]["code"], "invalid_api_key");
    let (s, _, _) = h
        .bearer(
            Method::POST,
            &h.preview_host,
            "/mcp",
            Some(&tok_full),
            Some(json!({"jsonrpc":"2.0","id":1,"method":"initialize"})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (s, hdrs, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        hdrs.get("mcp-protocol-version").and_then(|x| x.to_str().ok()),
        Some("2025-03-26")
    );
    assert_eq!(v["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(v["result"]["serverInfo"]["name"], "kurokeep");

    let (s, _, _) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);

    let (s, _, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
        )
        .await;
    assert_eq!((s, &v["result"]), (StatusCode::OK, &json!({})));

    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "unknown/op" }),
        )
        .await;
    assert_eq!(v["error"]["code"], -32601);

    // Scoped tools/list: generate-only key sees model tool and not SQL tool; SQL call is forbidden.
    let sql_tool = format!("sql__{}__lookup_item", h.sql_res_id);
    let model_tool = format!("model__{}", h.good_model_id);

    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_gen,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" }),
        )
        .await;
    let gen_names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(gen_names.contains(&model_tool.as_str()));
    assert!(!gen_names.contains(&sql_tool.as_str()));

    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_gen,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": sql_tool, "arguments": { "region": "north" } }
            }),
        )
        .await;
    assert_eq!(v["error"]["code"], -32002);

    // Full-scope key sees SQL + model tools and runs a governed SQL query + model generation.
    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/list" }),
        )
        .await;
    let full_names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(full_names.contains(&sql_tool.as_str()));
    assert!(full_names.contains(&model_tool.as_str()));

    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": { "name": sql_tool, "arguments": { "region": "north" } }
            }),
        )
        .await;
    assert_eq!(v["result"]["isError"], false, "sql tool: {v}");
    assert_eq!(
        v["result"]["structuredContent"]["rows"],
        json!([[1, "north", 42]])
    );

    let sql_req_key: Option<Uuid> = sqlx::query_scalar(
        "SELECT api_key_id FROM resource_requests WHERE resource_id = $1 AND operation = 'sql.query' AND outcome = 'ok' LIMIT 1",
    )
    .bind(&h.sql_res_id)
    .fetch_one(&h.db)
    .await
    .expect("sql request row");
    assert_eq!(sql_req_key.map(|u| u.to_string()).as_deref(), Some(key_full_id));

    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": model_tool, "arguments": { "prompt": "Hello via MCP" } }
            }),
        )
        .await;
    assert_eq!(v["result"]["isError"], false, "model tool: {v}");
    assert!(
        !v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .is_empty()
    );
    let structured = v["result"]["structuredContent"].as_object().expect("structured");
    assert!(
        !structured.contains_key("finish_reason"),
        "this provider reports no finish reason: {v}"
    );

    // Prompts & sanitized metadata resources over MCP.
    let (ps, pv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/prompts",
            Some(json!({
                "id": "mcp-greet",
                "display_name": "MCP Greet",
                "app_id": h.app_id,
                "system_template": "Be concise.",
                "user_template": "Hi {{name}}"
            })),
        )
        .await;
    assert_eq!(ps, StatusCode::CREATED, "prompt: {pv}");

    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({ "jsonrpc": "2.0", "id": 9, "method": "prompts/list" }),
        )
        .await;
    assert!(
        v["result"]["prompts"]
            .as_array()
            .expect("prompts")
            .iter()
            .any(|p| p["name"] == "mcp-greet")
    );
    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "prompts/get",
                "params": { "name": "mcp-greet", "arguments": { "name": "Ada" } }
            }),
        )
        .await;
    assert_eq!(v["result"]["messages"][1]["content"]["text"], "Hi Ada");

    let sql_uri = format!("kurokeep://sql/{}", h.sql_res_id);
    let legacy_sql_uri = format!("kurogate://sql/{}", h.sql_res_id);
    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({ "jsonrpc": "2.0", "id": 11, "method": "resources/list" }),
        )
        .await;
    assert!(
        v["result"]["resources"]
            .as_array()
            .expect("resources")
            .iter()
            .any(|r| r["uri"] == sql_uri)
    );
    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({ "jsonrpc": "2.0", "id": 12, "method": "resources/read", "params": { "uri": sql_uri } }),
        )
        .await;
    let read_text = v["result"]["contents"][0]["text"].as_str().expect("text");
    assert!(read_text.contains("lookup_item"));
    assert!(
        !read_text.contains("SELECT id, region"),
        "must never leak SQL body"
    );

    let (_, _, v) = h
        .mcp(
            &h.app_host,
            &tok_full,
            json!({ "jsonrpc": "2.0", "id": 13, "method": "resources/read", "params": { "uri": legacy_sql_uri } }),
        )
        .await;
    assert_eq!(v["error"]["code"], -32602);

    super::modern::assert_modern_mcp(h, &tok_full, &tok_gen).await;
}
