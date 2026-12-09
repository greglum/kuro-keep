//! Streaming format failure tests for `POST /v1/messages`: a provider stream that
//! violates the Anthropic block state machine records `upstream_failed` while still settling
//! reported usage instead of misclassifying the adapter drop as `client_disconnect`.

use std::time::Duration;

use axum::{
    Router,
    http::{Method, StatusCode, header},
    routing::post,
};
use serde_json::json;
use tokio::net::TcpListener;

use super::{admin_post, parse_sse, sample_tools, x_msg};
use crate::gp_support::setup;

#[tokio::test]
async fn resumed_tool_block_records_upstream_failed_and_preserves_settlement() {
    const SSE: &str = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_0\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"Sea\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"interleaved text\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"ttle\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":45,\"total_tokens\":165}}\n\n",
        "data: [DONE]\n\n"
    );

    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async move { ([(header::CONTENT_TYPE, "text/event-stream")], SSE) }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await });

    let h = setup().await;
    let tag = h.app_id.strip_prefix("gpapp-").unwrap_or("x");
    let model = format!("anth-bad-tool-{tag}");
    admin_post(
        &h,
        "/api/v1/admin/connections",
        json!({
            "id": model, "display_name": model, "protocol": "openai_compatible", "preset": "vllm",
            "base_url": format!("http://{addr}/v1"), "allow_private_network": true,
            "auth": { "kind": "none" }
        }),
    )
    .await;
    admin_post(
        &h,
        "/api/v1/admin/resources",
        json!({
            "id": model, "kind": "model", "display_name": model,
            "config": {
                "connection": model,
                "generate": { "model": "mock" },
                "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 }
            }
        }),
    )
    .await;
    for grant in [
        json!({ "type": "app_resource", "app_id": h.app_id, "resource_id": model, "operation": "model.generate" }),
        json!({ "type": "user_resource", "principal_id": h.user_id, "resource_id": model, "operation": "model.generate" }),
    ] {
        let (s, v) = h.admin(Method::POST, "/api/v1/admin/grants", grant).await;
        assert!(s.is_success(), "{s}: {v}");
    }

    let (status, _, bytes) = x_msg(
        &h,
        json!({
            "model": model,
            "max_tokens": 32,
            "stream": true,
            "tools": sample_tools(),
            "messages": [{ "role": "user", "content": "Weather in Seattle?" }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let raw = String::from_utf8(bytes).expect("utf8 sse");
    let events = parse_sse(&raw);
    assert!(
        events.iter().any(|(name, v)| {
            name == "error"
                && v["error"]["type"] == "api_error"
                && v["error"]["message"] == "Tool call resumed after its content block closed."
        }),
        "expected api_error SSE event, got: {raw}"
    );
    assert!(
        events.iter().all(|(name, _)| name != "message_stop"),
        "unexpected message_stop in aborted stream: {raw}"
    );

    type FinalizedRow = (String, String, Option<i64>, Option<i64>, Option<i64>);
    let (outcome, state, input_tokens, output_tokens, cost_micros) =
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let row: Option<FinalizedRow> = sqlx::query_as(
                    "SELECT r.outcome, p.state, p.input_tokens, p.output_tokens, p.cost_micros
                       FROM resource_requests r
                       JOIN paid_operations p ON p.request_id = r.id
                      WHERE r.app_id = $1 AND r.resource_id = $2
                      ORDER BY r.started_at DESC, r.id DESC
                      LIMIT 1",
                )
                .bind(&h.app_id)
                .bind(&model)
                .fetch_optional(&h.db)
                .await
                .expect("query outcomes");
                if let Some((out, st, inp, outp, cost)) = row
                    && out != "started"
                    && st != "reserved"
                    && st != "dispatched"
                {
                    break (out, st, inp, outp, cost);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("finalized request row");

    assert_eq!(outcome, "upstream_failed");
    assert_eq!(state, "settled");
    assert_eq!(input_tokens, Some(120));
    assert_eq!(output_tokens, Some(45));
    assert_eq!(cost_micros, Some(210));
    server.abort();
}
