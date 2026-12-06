use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::{
    anthropic_support::{parse_sse, user_body, x_msg},
    gp_support::{json_of, setup},
    responses_support::{id_st, ok, post_sse, send_json, set_store},
};

#[tokio::test]
async fn gateways_preserve_missing_provider_usage() {
    let h = setup().await;
    let prompt = "[[no-usage]] Hello";
    set_store(&h, true).await;

    let mut request = json!({
        "model": h.model_id, "input": prompt, "max_output_tokens": 32, "store": true,
    });
    let buffered = ok(&h, request.clone()).await;
    request["stream"] = json!(true);
    let events = post_sse(&h, request).await;
    let (event, completion) = events.last().expect("terminal response event");
    assert_eq!(event, "response.completed");
    for response in [&buffered, &completion["response"]] {
        assert_eq!(response["status"], "completed");
        assert_eq!(response.get("usage"), Some(&Value::Null));
        let id = response["id"].as_str().expect("response id");
        let stored = id_st(&h, &h.app_host, Method::GET, &h.token, id, StatusCode::OK).await;
        assert_eq!(stored.get("usage"), Some(&Value::Null));
    }

    let mut request = json!({
        "model": h.model_id, "messages": [{"role": "user", "content": prompt}], "max_tokens": 32,
    });
    let (status, body) = h.chat(request.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let chat = json_of(&body);
    assert_eq!(chat["choices"][0]["finish_reason"], "stop");
    assert_eq!(chat.get("usage"), Some(&Value::Null));
    request["stream"] = json!(true);
    request["stream_options"] = json!({"include_usage": true});
    let (status, body) = h.chat(request).await;
    assert_eq!(status, StatusCode::OK);
    let raw = String::from_utf8(body).expect("chat SSE");
    let mut chunks = raw.lines().filter_map(|line| line.strip_prefix("data: "));
    assert_eq!(chunks.next_back(), Some("[DONE]"));
    let usage_chunk: Value =
        serde_json::from_str(chunks.next_back().expect("usage chunk")).expect("usage chunk JSON");
    assert_eq!(usage_chunk["choices"], json!([]));
    assert_eq!(usage_chunk.get("usage"), Some(&Value::Null));

    let (status, _, body) = x_msg(&h, user_body(&h.model_id, prompt, true)).await;
    assert_eq!(status, StatusCode::OK);
    let events = parse_sse(&String::from_utf8(body).expect("Messages SSE"));
    let (event, start) = events.first().expect("message_start event");
    assert_eq!(event, "message_start");
    let estimate = start["message"]["usage"]["input_tokens"]
        .as_i64()
        .expect("input estimate");
    assert!(estimate > 0);
    let (_, delta) = events
        .iter()
        .find(|(event, _)| event == "message_delta")
        .expect("message_delta event");
    assert_eq!(
        delta["usage"],
        json!({"input_tokens": estimate, "output_tokens": 0})
    );

    let result = send_json(
        &h,
        &h.app_host,
        Method::POST,
        "/mcp",
        &h.token,
        Some(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": format!("model__{}", h.model_id),
                "arguments": {"prompt": prompt, "max_tokens": 32},
            },
        })),
        StatusCode::OK,
    )
    .await;
    assert_eq!(result["result"]["isError"], false, "{result}");
    assert_eq!(
        result["result"]["structuredContent"]["usage"],
        json!({"input_tokens": null, "output_tokens": null}),
    );
}
