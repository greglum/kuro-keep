//! Full-stack integration tests for model failover routing, governed Streamable HTTP MCP
//! (`POST /mcp`), expanded API key scopes, usage breakdowns, and Prometheus metrics.

#![allow(clippy::unwrap_used)]

mod mcp_support;

use axum::http::{Method, StatusCode, header};
use serde_json::{Value, json};
use sqlx::types::Uuid;

#[tokio::test]
async fn model_failover_routing_governed_mcp_and_metrics_work_end_to_end() {
    let h = mcp_support::setup().await;
    let (key_full_id, tok_full) = h.create_key("full-agent", &["model.generate", "sql.query"]).await;
    let (_key_gen_id, tok_gen) = h.create_key("gen-only", &["model.generate"]).await;

    // 1. Failover route from unreachable primary to healthy fixture backup.
    let (s, v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/routes",
            Some(json!({
                "id": "chat-prod",
                "display_name": "Production Chat Failover",
                "app_id": h.app_id,
                "strategy": "failover",
                "targets": [
                    { "resource_id": h.bad_model_id, "weight": 100 },
                    { "resource_id": h.good_model_id, "weight": 50 }
                ],
                "enabled": true
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "create route: {v}");

    let (s, _, raw) = h
        .bearer(Method::GET, &h.app_host, "/v1/models", Some(&tok_full), None)
        .await;
    assert_eq!(s, StatusCode::OK);
    let models_json: Value = serde_json::from_slice(&raw).expect("models json");
    let model_ids: Vec<&str> = models_json["data"]
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(
        model_ids.contains(&"chat-prod"),
        "route alias in /v1/models: {models_json}"
    );

    // Sync chat through failover route automatically falls back to good_backup.
    let (s, hdrs, raw) = h
        .bearer(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            Some(json!({
                "model": "chat-prod",
                "messages": [{ "role": "user", "content": "Hello failover" }],
                "stream": false
            })),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "sync failover: {}",
        String::from_utf8_lossy(&raw)
    );
    assert_eq!(
        hdrs.get("x-kurokeep-route").and_then(|v| v.to_str().ok()),
        Some("chat-prod")
    );
    assert_eq!(
        hdrs.get("x-kurokeep-model").and_then(|v| v.to_str().ok()),
        Some(h.good_model_id.as_str())
    );
    let chat_json: Value = serde_json::from_slice(&raw).expect("chat json");
    assert_eq!(chat_json["model"], "chat-prod");
    assert!(
        !chat_json["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("")
            .is_empty()
    );

    let primary_state: String = sqlx::query_scalar(
        "SELECT state FROM paid_operations WHERE resource_id = $1 ORDER BY reserved_at DESC LIMIT 1",
    )
    .bind(&h.bad_model_id)
    .fetch_one(&h.db)
    .await
    .expect("primary paid row");
    assert_eq!(primary_state, "released_no_charge");

    // Deterministic failover + idempotency replay accounting check:
    // 1) Primary fails cleanly (released_no_charge), backup settles once.
    // 2) Replaying the exact same Idempotency-Key returns duplicate pointing to the settled backup
    //    with zero extra upstream calls and zero extra reservations.
    // 3) Reusing the same Idempotency-Key with a different body is rejected with 409 conflict.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("unix time")
        .as_secs();
    let idem_key = format!("v1.{now}.failoverreplay0001");
    let replay_body = json!({
        "model": "chat-prod",
        "messages": [{ "role": "user", "content": "Idempotent failover check" }],
        "stream": false
    });
    let dispatches_before = h.rec.total();
    let (s1, hdrs1, raw1) = h
        .bearer_with_headers(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            &[("idempotency-key", &idem_key)],
            Some(replay_body.clone()),
        )
        .await;
    assert_eq!(
        s1,
        StatusCode::OK,
        "first idempotent failover: {}",
        String::from_utf8_lossy(&raw1)
    );
    assert_eq!(
        hdrs1.get("x-kurokeep-model").and_then(|v| v.to_str().ok()),
        Some(h.good_model_id.as_str())
    );
    assert_eq!(
        h.rec.total(),
        dispatches_before + 1,
        "exactly one backup upstream dispatch"
    );
    let paid_count_after_first: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM paid_operations WHERE app_id = $1")
            .bind(&h.app_id)
            .fetch_one(&h.db)
            .await
            .expect("paid count");
    let settled_req_id: Uuid = sqlx::query_scalar(
        "SELECT request_id FROM paid_operations WHERE resource_id = $1 AND state = 'settled' ORDER BY reserved_at DESC LIMIT 1",
    )
    .bind(&h.good_model_id)
    .fetch_one(&h.db)
    .await
    .expect("settled backup id");

    let (s2, _, raw2) = h
        .bearer_with_headers(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            &[("idempotency-key", &idem_key)],
            Some(replay_body),
        )
        .await;
    assert_eq!(
        s2,
        StatusCode::OK,
        "replay status: {}",
        String::from_utf8_lossy(&raw2)
    );
    let replay_json: Value = serde_json::from_slice(&raw2).expect("replay json");
    assert_eq!(replay_json["duplicate"], true, "replay response: {replay_json}");
    assert_eq!(replay_json["request_id"], settled_req_id.to_string());
    assert_eq!(replay_json["billing_state"], "settled");
    assert_eq!(
        h.rec.total(),
        dispatches_before + 1,
        "replay must not hit upstream again"
    );
    let paid_count_after_replay: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM paid_operations WHERE app_id = $1")
            .bind(&h.app_id)
            .fetch_one(&h.db)
            .await
            .expect("paid count replay");
    assert_eq!(
        paid_count_after_replay, paid_count_after_first,
        "replay creates zero reservations"
    );

    let (s3, _, raw3) = h
        .bearer_with_headers(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            &[("idempotency-key", &idem_key)],
            Some(json!({
                "model": "chat-prod",
                "messages": [{ "role": "user", "content": "Different body same key" }],
                "stream": false
            })),
        )
        .await;
    assert_eq!(
        s3,
        StatusCode::CONFLICT,
        "conflict status: {}",
        String::from_utf8_lossy(&raw3)
    );
    assert_eq!(
        h.rec.total(),
        dispatches_before + 1,
        "conflict must not hit upstream"
    );

    // Exhausted failover route (only failing target) keeps the Idempotency-Key bound afterward.
    let (s_bad, v_bad) = h
        .admin(
            Method::POST,
            "/api/v1/admin/routes",
            Some(json!({
                "id": "chat-broken",
                "display_name": "Broken Route",
                "app_id": h.app_id,
                "strategy": "failover",
                "targets": [{ "resource_id": h.bad_model_id, "weight": 100 }],
                "enabled": true
            })),
        )
        .await;
    assert_eq!(s_bad, StatusCode::CREATED, "create broken route: {v_bad}");
    let broken_key = format!("v1.{now}.brokenkey000000002");
    let (sb1, _, _) = h
        .bearer_with_headers(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            &[("idempotency-key", &broken_key)],
            Some(json!({
                "model": "chat-broken",
                "messages": [{ "role": "user", "content": "All targets fail" }]
            })),
        )
        .await;
    assert_eq!(sb1, StatusCode::BAD_GATEWAY);
    let (sb2, _, _) = h
        .bearer_with_headers(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            &[("idempotency-key", &broken_key)],
            Some(json!({
                "model": "chat-broken",
                "messages": [{ "role": "user", "content": "Reused key with new body" }]
            })),
        )
        .await;
    assert_eq!(
        sb2,
        StatusCode::CONFLICT,
        "exhausted failover must keep key bound"
    );
    let _ = h
        .admin(Method::DELETE, "/api/v1/admin/routes/chat-broken", None)
        .await;

    // SSE stream through failover route also succeeds and sets routing headers.
    let (s, hdrs, raw) = h
        .bearer(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            Some(&tok_full),
            Some(json!({
                "model": "chat-prod",
                "messages": [{ "role": "user", "content": "Stream failover" }],
                "stream": true,
                "stream_options": { "include_usage": true }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        hdrs.get("x-kurokeep-route").and_then(|v| v.to_str().ok()),
        Some("chat-prod")
    );
    assert_eq!(
        hdrs.get("x-kurokeep-model").and_then(|v| v.to_str().ok()),
        Some(h.good_model_id.as_str())
    );
    assert!(String::from_utf8_lossy(&raw).contains("data: [DONE]"));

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
    assert_eq!(
        sql_req_key.map(|u| u.to_string()).as_deref(),
        Some(key_full_id.as_str())
    );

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
    for read_uri in [&sql_uri, &legacy_sql_uri] {
        let (_, _, v) = h
            .mcp(
                &h.app_host,
                &tok_full,
                json!({ "jsonrpc": "2.0", "id": 12, "method": "resources/read", "params": { "uri": read_uri } }),
            )
            .await;
        let read_text = v["result"]["contents"][0]["text"].as_str().expect("text");
        assert!(read_text.contains("lookup_item"));
        assert!(
            !read_text.contains("SELECT id, region"),
            "must never leak SQL body"
        );
    }

    // 3. Usage breakdown + Prometheus metrics endpoints.
    let (s, bd) = h
        .admin(
            Method::GET,
            &format!("/api/v1/admin/usage/breakdown?days=30&app_id={}", h.app_id),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "breakdown: {bd}");
    assert_eq!(bd["window_days"], 30);
    assert!(!bd["by_model"].as_array().expect("by_model").is_empty());
    assert!(
        bd["by_key"]
            .as_array()
            .expect("by_key")
            .iter()
            .any(|k| k["key_id"] == key_full_id && k["requests"].as_i64().unwrap_or(0) >= 3)
    );

    let (s, hdrs, raw) = h.admin_raw(Method::GET, "/api/v1/admin/metrics", None).await;
    assert_eq!(s, StatusCode::OK);
    let ct = hdrs
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.starts_with("text/plain; version=0.0.4"), "content-type: {ct}");
    let metrics = String::from_utf8_lossy(&raw);
    for needle in [
        "# TYPE kurokeep_requests_total counter",
        "# TYPE kurokeep_tokens_total counter",
        "# TYPE kurokeep_cost_micros_total counter",
        "# TYPE kurokeep_guardrail_events_total counter",
        "# TYPE kurokeep_retained_requests gauge",
        "# TYPE kurokeep_retained_tokens gauge",
        "# TYPE kurokeep_retained_cost_micros gauge",
        "# TYPE kurokeep_retained_guardrail_events gauge",
        "kurokeep_requests_total{",
        "kurokeep_tokens_total{",
        "kurokeep_cost_micros_total{",
        "kurokeep_retained_requests{",
        "kurokeep_retained_tokens{",
        "kurokeep_retained_cost_micros{",
        "kurokeep_active_api_keys 2",
        "kurokeep_enabled_routes 1",
        "kurokeep_enabled_prompts 1",
    ] {
        assert!(metrics.contains(needle), "missing {needle} in:\n{metrics}");
    }

    // Route update + delete lifecycle.
    let (s, _) = h
        .admin(
            Method::PATCH,
            "/api/v1/admin/routes/chat-prod",
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = h
        .admin(Method::DELETE, "/api/v1/admin/routes/chat-prod", None)
        .await;
    assert_eq!(s, StatusCode::OK);

    // Clean up test reader role from the shared PostgreSQL cluster.
    let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "REASSIGN OWNED BY {} TO CURRENT_USER; DROP OWNED BY {}; DROP ROLE IF EXISTS {}",
        h.reader_role, h.reader_role, h.reader_role
    )))
    .execute(&h.db)
    .await;
}
