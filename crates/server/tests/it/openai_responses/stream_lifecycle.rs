//! Integration tests for Wave 42: tracked `POST /v1/responses` streaming owner lifecycle
//! across client disconnects, plus explicit `StreamAbort` outcome classification on output
//! guardrail buffer overflow.

use std::{convert::Infallible, time::Duration};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::State as AxumState,
    http::{Method, StatusCode, header},
    routing::post,
};
use futures::StreamExt;
use serde_json::json;
use tokio::{
    net::TcpListener,
    sync::{mpsc, watch},
};
use tower::ServiceExt;

use crate::{
    gp_support::{json_of, setup},
    responses_support::{add_model, ap, ev_has, parse_sse, raw_req, set_store, txt},
};

#[tokio::test]
async fn responses_stream_disconnect_persists_stored_response_and_output_guardrail_hits() {
    let h = setup().await;
    set_store(&h, true).await;

    ap(
        &h,
        "/api/v1/admin/guardrails",
        json!({
            "id": "resp-out-redact",
            "display_name": "Responses output SSN redaction",
            "app_id": h.app_id,
            "stage": "output",
            "action": "redact",
            "priority": 10,
            "rules": [{ "kind": "pii", "kinds": ["ssn"] }]
        }),
    )
    .await;

    let (gate_tx, gate_rx) = watch::channel(false);
    let app = Router::new()
        .route(
            "/v1/generate",
            post(|AxumState(rx): AxumState<watch::Receiver<bool>>| async move {
                let (chunk_tx, chunk_rx) = mpsc::channel::<Bytes>(4);
                tokio::spawn(async move {
                    if chunk_tx
                        .send(Bytes::from_static(
                            b"{\"type\":\"delta\",\"text\":\"Contact \"}\n",
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let mut gate = rx;
                    if gate.wait_for(|open| *open).await.is_err() {
                        return;
                    }
                    let _ = chunk_tx
                        .send(Bytes::from_static(
                            concat!(
                                "{\"type\":\"delta\",\"text\":\"123-45-6789 done\"}\n",
                                "{\"type\":\"usage\",\"input_tokens\":6,\"output_tokens\":4}\n",
                                "{\"type\":\"done\"}\n"
                            )
                            .as_bytes(),
                        ))
                        .await;
                });
                let stream = futures::stream::unfold(chunk_rx, |mut rx| async move {
                    rx.recv().await.map(|b| (Ok::<_, Infallible>(b), rx))
                });
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/x-ndjson")],
                    Body::from_stream(stream),
                )
            }),
        )
        .with_state(gate_rx);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let model_id = "resp-disconnect-owner";
    add_model(
        &h,
        model_id,
        json!({ "provider": "http_fixture", "endpoint": format!("http://{addr}") }),
    )
    .await;

    let auth = format!("Bearer {}", h.token);
    let req = h.req(
        Method::POST,
        &h.app_host,
        "/v1/responses",
        &[("authorization", auth.as_str())],
        Some(json!({
            "model": model_id,
            "input": "send pii slowly",
            "stream": true,
            "store": true,
            "max_output_tokens": 32
        })),
    );
    let resp = h.router.clone().oneshot(req).await.expect("oneshot");
    assert_eq!(resp.status(), StatusCode::OK);

    let mut body = resp.into_body().into_data_stream();
    let mut initial = Vec::new();
    let response_id = loop {
        let chunk = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("first sse chunk timeout")
            .expect("sse chunk")
            .expect("chunk bytes");
        initial.extend_from_slice(&chunk);
        let events = parse_sse(&initial);
        if let Some((_, payload)) = events.iter().find(|(ev, _)| ev == "response.created") {
            break payload["response"]["id"]
                .as_str()
                .expect("response id")
                .to_owned();
        }
    };

    // Simulate HTTP client disconnect before the second chunk and completion arrive.
    drop(body);
    gate_tx.send_replace(true);

    let persisted = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (st, _, raw) = raw_req(
                &h,
                &h.app_host,
                Method::GET,
                &format!("/v1/responses/{response_id}"),
                &h.token,
                &[],
                None,
            )
            .await;
            if st == StatusCode::OK {
                let v = json_of(&raw);
                if v["status"] == "completed" {
                    break v;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("tracked owner failed to persist completed response after client disconnect");

    let text = txt(&persisted);
    assert!(text.contains("[REDACTED:SSN]"), "expected redacted SSN in {text}");
    assert!(
        !text.contains("123-45-6789"),
        "raw SSN leaked into stored response: {text}"
    );

    let hits: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(match_count), 0) FROM guardrail_hits WHERE app_id = $1 AND policy_id = 'resp-out-redact'",
    )
    .bind(&h.app_id)
    .fetch_one(&h.db)
    .await
    .expect("guardrail hits");
    assert!(
        hits >= 1,
        "expected persisted output guardrail hit after disconnect"
    );

    let paid_state: String = sqlx::query_scalar(
        "SELECT state FROM paid_operations WHERE app_id = $1 AND resource_id = $2 ORDER BY reserved_at DESC LIMIT 1",
    )
    .bind(&h.app_id)
    .bind(model_id)
    .fetch_one(&h.db)
    .await
    .expect("paid state");
    assert_eq!(paid_state, "settled");

    let outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM resource_requests WHERE app_id = $1 AND resource_id = $2 ORDER BY started_at DESC, id DESC LIMIT 1",
    )
    .bind(&h.app_id)
    .bind(model_id)
    .fetch_one(&h.db)
    .await
    .expect("request outcome");
    assert_eq!(outcome, "client_disconnect");
    server.abort();
}

async fn wait_finalized_request(
    h: &crate::gp_support::Harness,
    model_id: &str,
    before_count: i64,
) -> (String, String, Option<i64>, Option<i64>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let total_now: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM resource_requests WHERE app_id = $1 AND resource_id = $2",
            )
            .bind(&h.app_id)
            .bind(model_id)
            .fetch_one(&h.db)
            .await
            .expect("count now");
            if total_now > before_count {
                let row: Option<(String, String, Option<i64>, Option<i64>)> = sqlx::query_as(
                    "SELECT r.outcome, p.state, p.input_tokens, p.output_tokens
                       FROM resource_requests r
                       JOIN paid_operations p ON p.request_id = r.id
                      WHERE r.app_id = $1 AND r.resource_id = $2
                      ORDER BY r.started_at DESC, r.id DESC
                      LIMIT 1",
                )
                .bind(&h.app_id)
                .bind(model_id)
                .fetch_optional(&h.db)
                .await
                .expect("query outcomes");
                if let Some((out, st, in_tokens, out_tokens)) = row
                    && out != "started"
                    && st != "reserved"
                    && st != "dispatched"
                {
                    break (out, st, in_tokens, out_tokens);
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("owner did not finalize request/paid rows")
}

#[tokio::test]
async fn streaming_buffer_limit_exceeded_records_content_filter_and_settles_billing() {
    let h = setup().await;

    ap(
        &h,
        "/api/v1/admin/guardrails",
        json!({
            "id": "overflow-out-audit",
            "display_name": "Responses output overflow audit",
            "app_id": h.app_id,
            "stage": "output",
            "action": "audit",
            "priority": 10,
            "rules": [{ "kind": "prompt_injection" }]
        }),
    )
    .await;

    let app = Router::new().route(
        "/v1/generate",
        post(|| async move {
            // Emit 4 deltas (< BUFFER = 16) so the entire response fits inside the internal mpsc
            // channel without blocking `drive()`, exercising the FIFO `StreamMsg::Drain` barrier.
            let chunk = "a".repeat(600 * 1024);
            let mut lines = String::new();
            for _ in 0..4 {
                lines.push_str(&format!("{{\"type\":\"delta\",\"text\":\"{chunk}\"}}\n"));
            }
            lines.push_str("{\"type\":\"usage\",\"input_tokens\":12,\"output_tokens\":75000}\n");
            lines.push_str("{\"type\":\"done\"}\n");
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/x-ndjson")],
                lines,
            )
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let model_id = "resp-buffer-overflow";
    add_model(
        &h,
        model_id,
        json!({ "provider": "http_fixture", "endpoint": format!("http://{addr}") }),
    )
    .await;

    for (idx, is_stream) in [true, false].into_iter().enumerate() {
        let before_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM resource_requests WHERE app_id = $1 AND resource_id = $2",
        )
        .bind(&h.app_id)
        .bind(model_id)
        .fetch_one(&h.db)
        .await
        .expect("count before");

        let (status, _, raw) = raw_req(
            &h,
            &h.app_host,
            Method::POST,
            "/v1/responses",
            &h.token,
            &[],
            Some(json!({
                "model": model_id,
                "input": format!("emit huge output {idx}"),
                "stream": is_stream,
                "store": false,
                "max_output_tokens": 1024
            })),
        )
        .await;
        if is_stream {
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&raw));
            let events = parse_sse(&raw);
            assert!(ev_has(&events, "response.failed"), "{events:?}");
            let failed = events
                .iter()
                .find(|(ev, _)| ev == "response.failed")
                .map(|(_, v)| v)
                .expect("failed event");
            assert_eq!(failed["response"]["error"]["code"], "content_filter");
        } else {
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{}",
                String::from_utf8_lossy(&raw)
            );
        }

        let (outcome, paid_state, input_toks, output_toks) =
            wait_finalized_request(&h, model_id, before_count).await;

        assert_eq!(outcome, "content_filter", "stream={is_stream}");
        assert_eq!(paid_state, "settled", "stream={is_stream}");
        assert_eq!(input_toks, Some(12), "stream={is_stream}");
        assert_eq!(output_toks, Some(75_000), "stream={is_stream}");
    }
    server.abort();
}

#[tokio::test]
async fn output_guardrail_block_records_content_filter_and_settles_billing() {
    let h = setup().await;

    ap(
        &h,
        "/api/v1/admin/guardrails",
        json!({
            "id": "resp-out-block",
            "display_name": "Responses output SSN block",
            "app_id": h.app_id,
            "stage": "output",
            "action": "block",
            "priority": 10,
            "rules": [{ "kind": "pii", "kinds": ["ssn"] }]
        }),
    )
    .await;

    let app = Router::new().route(
        "/v1/generate",
        post(|| async move {
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/x-ndjson")],
                concat!(
                    "{\"type\":\"delta\",\"text\":\"Contact 123-45-6789\"}\n",
                    "{\"type\":\"usage\",\"input_tokens\":6,\"output_tokens\":4}\n",
                    "{\"type\":\"done\"}\n"
                ),
            )
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let model_id = "resp-out-block-model";
    add_model(
        &h,
        model_id,
        json!({ "provider": "http_fixture", "endpoint": format!("http://{addr}") }),
    )
    .await;

    for (idx, is_stream) in [true, false].into_iter().enumerate() {
        let before_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM resource_requests WHERE app_id = $1 AND resource_id = $2",
        )
        .bind(&h.app_id)
        .bind(model_id)
        .fetch_one(&h.db)
        .await
        .expect("count before");

        let hits_before: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(match_count), 0) FROM guardrail_hits WHERE app_id = $1 AND policy_id = 'resp-out-block'",
        )
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("hits before");

        let (status, _, raw) = raw_req(
            &h,
            &h.app_host,
            Method::POST,
            "/v1/responses",
            &h.token,
            &[],
            Some(json!({
                "model": model_id,
                "input": format!("emit ssn {idx}"),
                "stream": is_stream,
                "store": false,
                "max_output_tokens": 64
            })),
        )
        .await;

        let body_str = String::from_utf8_lossy(&raw);
        assert!(
            !body_str.contains("123-45-6789"),
            "blocked SSN leaked in body (stream={is_stream}): {body_str}"
        );
        if is_stream {
            assert_eq!(status, StatusCode::OK, "{body_str}");
            let events = parse_sse(&raw);
            assert!(ev_has(&events, "response.failed"), "{events:?}");
            let failed = events
                .iter()
                .find(|(ev, _)| ev == "response.failed")
                .map(|(_, v)| v)
                .expect("failed event");
            assert_eq!(failed["response"]["error"]["code"], "content_filter");
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body_str}");
            assert_eq!(json_of(&raw)["error"]["code"], "content_filter");
        }

        let (outcome, paid_state, input_toks, output_toks) =
            wait_finalized_request(&h, model_id, before_count).await;
        assert_eq!(outcome, "content_filter", "stream={is_stream}");
        assert_eq!(paid_state, "settled", "stream={is_stream}");
        assert_eq!(input_toks, Some(6), "stream={is_stream}");
        assert_eq!(output_toks, Some(4), "stream={is_stream}");

        let hits_after: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(match_count), 0) FROM guardrail_hits WHERE app_id = $1 AND policy_id = 'resp-out-block'",
        )
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("hits after");
        assert_eq!(
            hits_after - hits_before,
            1,
            "expected exactly 1 guardrail hit per request (no Drain+Done double evaluation) for stream={is_stream}"
        );
    }
    server.abort();
}
