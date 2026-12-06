//! Full-stack OpenTelemetry GenAI integration tests: OTLP/HTTP JSON trace + metric export,
//! `SecretRef` collector headers, W3C `traceparent` inbound/outbound propagation, MCP tool span
//! nesting (`execute_tool` -> `sql.query` / `chat`), metadata privacy, and non-blocking drop handling.

#![allow(clippy::unwrap_used)]

use std::time::Duration;

use axum::http::{Method, StatusCode, header};
use serde_json::{Value, json};
use sqlx::types::Uuid;

use crate::otel_support;

fn attr_val<'a>(span: &'a Value, key: &str) -> Option<&'a Value> {
    span["attributes"]
        .as_array()?
        .iter()
        .find(|a| a["key"] == key)
        .map(|a| &a["value"])
}

#[tokio::test]
async fn otel_exports_genai_traces_metrics_and_propagates_w3c_traceparent() {
    let (collector_addr, collector) = otel_support::spawn_collector().await;
    let auth_secret_path = std::env::temp_dir().join(format!("kkp-otel-auth-{}", Uuid::new_v4().simple()));
    std::fs::write(&auth_secret_path, "Bearer otel-secret-token-42").expect("write auth secret");

    let h = otel_support::setup(json!({
        "endpoint": format!("http://{collector_addr}"),
        "service_name": "kurokeep-test",
        "allow_private_endpoint": true,
        "export_interval_secs": 1,
        "sample_ratio": 1.0,
        "headers": {
            "authorization": format!("file:{}", auth_secret_path.display())
        },
        "resource_attributes": {
            "deployment.environment.name": "test"
        }
    }))
    .await;

    let chat_trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
    let inbound_chat_tp = format!("00-{chat_trace_id}-00f067aa0ba902b7-01");
    let (s, hdrs, _) = h
        .bearer(
            "/v1/chat/completions",
            &[
                ("traceparent", &inbound_chat_tp),
                ("tracestate", "rojo=00f067aa0ba902b7"),
            ],
            json!({
                "model": h.model_id,
                "messages": [{ "role": "user", "content": "Hello CANARY_SECRET_PROMPT_9911" }],
                "stream": false
            }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let echoed_tp = hdrs
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .expect("response traceparent");
    assert!(echoed_tp.starts_with(&format!("00-{chat_trace_id}-")));
    assert!(echoed_tp.ends_with("-01"));
    let chat_req_span_id = echoed_tp.split('-').nth(2).expect("chat span id").to_owned();

    let sql_tool = format!("sql__{}__lookup_item", h.sql_res_id);
    let sql_trace_id = "11111111111111112222222222222222";
    let (s, mcp_hdrs, sql_res) = h
        .bearer(
            "/mcp",
            &[("traceparent", &format!("00-{sql_trace_id}-3333333333333333-01"))],
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": sql_tool,
                    "arguments": { "region": "CANARY_SQL_PARAM_7733" }
                }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(sql_res["result"]["isError"], false, "sql tool: {sql_res}");
    let mcp_req_tp = mcp_hdrs
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .expect("mcp response traceparent");
    let mcp_req_span_id = mcp_req_tp.split('-').nth(2).expect("span id").to_owned();

    let model_tool = format!("model__{}", h.model_id);
    let mcp_model_trace_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let (s, _, model_res) = h
        .bearer(
            "/mcp",
            &[(
                "traceparent",
                &format!("00-{mcp_model_trace_id}-bbbbbbbbbbbbbbbb-01"),
            )],
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": model_tool,
                    "arguments": { "prompt": "Hello via MCP" }
                }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(model_res["result"]["isError"], false, "model tool: {model_res}");

    let long_op = "a".repeat(200);
    let (bad_s, _, bad_rpc) = h
        .bearer(
            "/mcp",
            &[("traceparent", &format!("00-{sql_trace_id}-4444444444444444-01"))],
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": format!("sql__{}__{long_op}", h.sql_res_id), "arguments": {} }
            }),
        )
        .await;
    assert_eq!(bad_s, StatusCode::OK);
    assert_eq!(bad_rpc["error"]["code"], -32602);

    h.res_handle.shutdown(Duration::from_secs(5)).await;

    let trace_batches = collector.traces();
    let metric_batches = collector.metrics();
    assert!(!trace_batches.is_empty(), "expected /v1/traces batches");
    assert!(!metric_batches.is_empty(), "expected /v1/metrics batches");
    for (hdrs, _) in trace_batches.iter().chain(metric_batches.iter()) {
        assert_eq!(
            hdrs.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
            Some("Bearer otel-secret-token-42")
        );
    }

    let res_attrs = trace_batches[0].1["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .expect("resource attrs");
    assert!(
        res_attrs
            .iter()
            .any(|a| a["key"] == "service.name" && a["value"]["stringValue"] == "kurokeep-test")
    );
    assert!(res_attrs.iter().any(|a| a["key"] == "service.version"));
    assert!(
        res_attrs
            .iter()
            .any(|a| a["key"] == "deployment.environment.name" && a["value"]["stringValue"] == "test")
    );

    let mut spans = Vec::new();
    for (_, batch) in &trace_batches {
        if let Some(arr) = batch["resourceSpans"][0]["scopeSpans"][0]["spans"].as_array() {
            spans.extend(arr.iter().cloned());
        }
    }

    let chat_srv_span = spans
        .iter()
        .find(|s| s["traceId"] == chat_trace_id && s["kind"] == 2)
        .expect("SERVER span for /v1/chat/completions");
    assert_eq!(chat_srv_span["spanId"], chat_req_span_id);
    assert_eq!(chat_srv_span["parentSpanId"], "00f067aa0ba902b7");
    assert_eq!(chat_srv_span["traceState"], "rojo=00f067aa0ba902b7");
    assert_eq!(
        attr_val(chat_srv_span, "http.route"),
        Some(&json!({ "stringValue": "/v1/chat/completions" }))
    );

    let chat_span = spans
        .iter()
        .find(|s| {
            s["traceId"] == chat_trace_id
                && attr_val(s, "gen_ai.operation.name") == Some(&json!({ "stringValue": "chat" }))
        })
        .expect("chat span exported");
    assert_eq!(chat_span["parentSpanId"], chat_req_span_id);
    assert_eq!(
        attr_val(chat_span, "gen_ai.provider.name"),
        Some(&json!({ "stringValue": "kurokeep.fixture" }))
    );
    let inp_tok: i64 = attr_val(chat_span, "gen_ai.usage.input_tokens").unwrap()["intValue"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let out_tok: i64 = attr_val(chat_span, "gen_ai.usage.output_tokens").unwrap()["intValue"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(inp_tok > 0 && out_tok > 0);
    assert!(attr_val(chat_span, "kurokeep.cost_micros").is_some());
    let chat_span_id = chat_span["spanId"].as_str().unwrap();
    let expected_outbound_tp = format!("00-{chat_trace_id}-{chat_span_id}-01");
    assert!(
        h.rec
            .traceparents()
            .into_iter()
            .flatten()
            .any(|tp| tp == expected_outbound_tp),
        "fixture must receive outbound traceparent {expected_outbound_tp}"
    );

    let sql_srv_span = spans
        .iter()
        .find(|s| s["traceId"] == sql_trace_id && s["kind"] == 2 && s["spanId"] == mcp_req_span_id)
        .expect("SERVER span for /mcp sql call");
    assert_eq!(sql_srv_span["parentSpanId"], "3333333333333333");
    assert_eq!(
        attr_val(sql_srv_span, "http.route"),
        Some(&json!({ "stringValue": "/mcp" }))
    );

    let sql_exec_span = spans
        .iter()
        .find(|s| {
            s["traceId"] == sql_trace_id
                && attr_val(s, "gen_ai.operation.name") == Some(&json!({ "stringValue": "execute_tool" }))
        })
        .expect("execute_tool span for sql");
    assert_eq!(sql_exec_span["parentSpanId"], mcp_req_span_id);
    assert_eq!(
        attr_val(sql_exec_span, "gen_ai.tool.name"),
        Some(&json!({ "stringValue": sql_tool }))
    );
    let sql_span = spans
        .iter()
        .find(|s| {
            s["traceId"] == sql_trace_id
                && attr_val(s, "gen_ai.operation.name") == Some(&json!({ "stringValue": "sql.query" }))
        })
        .expect("sql.query child span");
    assert_eq!(sql_span["parentSpanId"], sql_exec_span["spanId"]);
    assert_eq!(
        attr_val(sql_span, "kurokeep.sql_operation"),
        Some(&json!({ "stringValue": "lookup_item" }))
    );

    let model_exec_span = spans
        .iter()
        .find(|s| {
            s["traceId"] == mcp_model_trace_id
                && attr_val(s, "gen_ai.operation.name") == Some(&json!({ "stringValue": "execute_tool" }))
        })
        .expect("execute_tool span for model");
    assert_eq!(
        attr_val(model_exec_span, "gen_ai.tool.name"),
        Some(&json!({ "stringValue": model_tool }))
    );
    let nested_chat = spans
        .iter()
        .find(|s| {
            s["traceId"] == mcp_model_trace_id
                && attr_val(s, "gen_ai.operation.name") == Some(&json!({ "stringValue": "chat" }))
        })
        .expect("nested chat span under execute_tool");
    assert_eq!(nested_chat["parentSpanId"], model_exec_span["spanId"]);

    let metric_names: Vec<String> = metric_batches
        .iter()
        .flat_map(|(_, b)| {
            b["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m["name"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect();
    for expected in [
        "gen_ai.client.token.usage",
        "gen_ai.client.operation.duration",
        "gen_ai.server.time_to_first_token",
        "kurokeep.cost.micros",
    ] {
        assert!(
            metric_names.iter().any(|n| n == expected),
            "missing metric {expected} in {metric_names:?}"
        );
    }

    let serialized_all = format!("{trace_batches:?} {metric_batches:?}");
    assert!(!serialized_all.contains("CANARY_SECRET_PROMPT_9911"));
    assert!(!serialized_all.contains("CANARY_SQL_PARAM_7733"));
    assert!(!serialized_all.contains(&"a".repeat(200)));
    let _ = std::fs::remove_file(auth_secret_path);
}

#[tokio::test]
async fn untrusted_parent_flag_is_blocked_at_zero_sample_ratio_and_partial_success_counts_drops() {
    let (collector_addr, collector) = otel_support::spawn_collector().await;
    collector.set_trace_reply(json!({ "partialSuccess": { "rejectedSpans": "2" } }));

    let h0 = otel_support::setup(json!({
        "endpoint": format!("http://{collector_addr}"),
        "allow_private_endpoint": true,
        "export_interval_secs": 1,
        "sample_ratio": 0.0
    }))
    .await;
    let blocked_trace = "55555555555555556666666666666666";
    let (s, hdrs, _) = h0
        .bearer(
            "/v1/chat/completions",
            &[("traceparent", &format!("00-{blocked_trace}-7777777777777777-01"))],
            json!({
                "model": h0.model_id,
                "messages": [{ "role": "user", "content": "Zero ratio blocks inbound sampled flag" }],
                "stream": false
            }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let echoed = hdrs
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .expect("traceparent");
    assert!(
        echoed.ends_with("-00"),
        "sample_ratio=0.0 must override untrusted sampled flag: {echoed}"
    );
    h0.res_handle.shutdown(Duration::from_secs(3)).await;
    assert!(
        collector.traces().is_empty(),
        "no spans should be exported when sampled=00"
    );

    let h1 = otel_support::setup(json!({
        "endpoint": format!("http://{collector_addr}"),
        "allow_private_endpoint": true,
        "export_interval_secs": 1,
        "sample_ratio": 1.0
    }))
    .await;
    let (s2, _, _) = h1
        .bearer(
            "/v1/chat/completions",
            &[],
            json!({
                "model": h1.model_id,
                "messages": [{ "role": "user", "content": "Partial success triggers drop counter" }],
                "stream": false
            }),
        )
        .await;
    assert_eq!(s2, StatusCode::OK);

    let mut dropped = 0u64;
    for _ in 0..30 {
        let (ms, _, raw) = h1.admin(Method::GET, "/api/v1/admin/metrics", None).await;
        assert_eq!(ms, StatusCode::OK);
        let text = String::from_utf8_lossy(&raw);
        if let Some(val) = text.lines().find_map(|l| {
            l.strip_prefix("kurokeep_telemetry_dropped_total ")
                .and_then(|v| v.trim().parse::<u64>().ok())
        }) && val >= 2
        {
            dropped = val;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        dropped >= 2,
        "expected partialSuccess rejectedSpans in dropped counter, got {dropped}"
    );
    h1.res_handle.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn unreachable_otlp_collector_never_blocks_requests_and_increments_drop_counter() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind port");
    let dead_addr = closed.local_addr().expect("dead addr");
    drop(closed);

    let h = otel_support::setup(json!({
        "endpoint": format!("http://{dead_addr}"),
        "allow_private_endpoint": true,
        "export_interval_secs": 1,
        "export_timeout_secs": 1,
        "sample_ratio": 1.0
    }))
    .await;

    let (s, _, _) = h
        .bearer(
            "/v1/chat/completions",
            &[],
            json!({
                "model": h.model_id,
                "messages": [{ "role": "user", "content": "Request succeeds cleanly" }],
                "stream": false
            }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    let mut dropped = 0u64;
    for _ in 0..30 {
        let (ms, _, raw) = h.admin(Method::GET, "/api/v1/admin/metrics", None).await;
        assert_eq!(ms, StatusCode::OK);
        let text = String::from_utf8_lossy(&raw);
        if let Some(val) = text.lines().find_map(|l| {
            l.strip_prefix("kurokeep_telemetry_dropped_total ")
                .and_then(|v| v.trim().parse::<u64>().ok())
        }) && val > 0
        {
            dropped = val;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(dropped > 0, "expected dropped counter > 0 after failed export");
    h.res_handle.shutdown(Duration::from_secs(2)).await;
}
