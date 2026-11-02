#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! AC07 (admission and duplicates), AC08 (streams, disconnects, failures, slow clients) and
//! AC09 (restart recovery, pruning, late settlement, reconciliation).

mod common;

use std::time::Duration;

use axum::{body::to_bytes, http::StatusCode};
use common::{Env, env, key, unique};
use futures::StreamExt;
use serde_json::{Value, json};
use uuid::Uuid;

fn generate_body(prompt: &str, max_tokens: u32) -> Value {
    json!({ "messages": [{ "role": "user", "content": prompt }], "max_tokens": max_tokens })
}

async fn model_env(tune: impl FnOnce(&mut kernel::config::Limits)) -> (Env, String) {
    let e = env(tune).await;
    let res = unique("gen");
    e.create_resource(&res, "model", e.model_config(16)).await;
    e.grant(&res, "model.generate").await;
    (e, res)
}

fn start_id(events: &[(String, Value)]) -> Uuid {
    events[0].1["request_id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn ac07_concurrent_admission_spends_once_and_duplicate_keys_never_redispatch() {
    let (e, res) = model_env(|_| {}).await;
    // "hello world" = 4 tokens, + 4 message overhead + 3 reply priming + 8 max_tokens = 19: the
    // budget fits exactly one.
    e.budget(19, None, 50).await;
    let path = format!("/_mw/api/v1/models/{res}/generate");
    let keys: Vec<String> = (0..16).map(|_| key()).collect();
    let mut tasks = Vec::new();
    for k in keys.clone() {
        let req = e.request(
            "POST",
            &path,
            false,
            &[("idempotency-key", &k)],
            generate_body("hello world", 8),
        );
        let router = e.router.clone();
        tasks.push(tokio::spawn(async move {
            let resp = tower::ServiceExt::oneshot(router, req).await.unwrap();
            let status = resp.status();
            let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }));
    }
    let mut ok = Vec::new();
    for (i, t) in tasks.into_iter().enumerate() {
        let (status, body) = t.await.unwrap();
        match status {
            StatusCode::OK => ok.push((i, body)),
            StatusCode::TOO_MANY_REQUESTS => assert!(body.contains("allowance_exhausted"), "{body}"),
            other => panic!("unexpected {other}: {body}"),
        }
    }
    assert_eq!(ok.len(), 1, "exactly one admission");
    assert_eq!(e.rec.total(), 1, "exactly one dispatch");
    let (winner, body) = &ok[0];
    let events = sse_events(body);
    assert_eq!(e.wait_terminal(start_id(&events)).await.0, "settled");

    // Same key, same request: original status, no second dispatch, no text replay.
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &keys[*winner])],
            generate_body("hello world", 8),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        (v["duplicate"].as_bool(), v["billing_state"].as_str()),
        (Some(true), Some("settled")),
        "{v}"
    );
    assert!(!v.to_string().contains("Fixture answer"));
    // Same key, different request: conflict.
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &keys[*winner])],
            generate_body("hello there", 8),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("idempotency_conflict"))
    );
    assert_eq!(e.rec.total(), 1);
}

#[tokio::test]
async fn ac08_streams_record_known_or_unresolved_usage_through_disconnects_failures_and_slow_clients() {
    // A client that leaves no longer ends the provider read, so a provider that never answers
    // is held to the model deadline; keep it short.
    let (e, res) = model_env(|l| l.model_timeout_secs = 4).await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    let path = format!("/_mw/api/v1/models/{res}/generate");

    // Normal: start, deltas, usage (settled with cost), exactly one done.
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            generate_body("tell me", 16),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let events = sse_events(v.as_str().unwrap());
    let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.first(), Some(&"start"));
    assert_eq!(&names[names.len() - 2..], &["usage", "done"]);
    let usage = &events[events.len() - 2].1;
    assert_eq!(usage["state"], "settled");
    assert!(usage["cost_micros"].as_i64().unwrap() > 0);

    // Mid-stream provider failure: partial output, usage unknown -> unresolved, one error.
    let (_, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            generate_body("a b c d [[fail-mid]]", 16),
        )
        .await;
    let events = sse_events(v.as_str().unwrap());
    let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["start", "delta", "delta", "usage", "error"], "{v}");
    assert_eq!(events[3].1["state"], "unresolved");
    assert_eq!(events[4].1["code"], "upstream_failed");
    assert_eq!(
        e.op_state(start_id(&events)).await.unwrap(),
        ("unresolved".into(), Some("provider_error".into()))
    );

    // Client disconnects mid-stream: the owner keeps reading the provider to its end-of-stream
    // usage and settles.
    let resp = e
        .send(e.request(
            "POST",
            &path,
            false,
            &[("idempotency-key", &key())],
            generate_body("one two three four [[slow]]", 16),
        ))
        .await;
    let mut stream = resp.into_body().into_data_stream();
    let mut seen = String::new();
    while !seen.contains("event: delta") {
        seen.push_str(&String::from_utf8_lossy(&stream.next().await.unwrap().unwrap()));
    }
    drop(stream);
    let id = start_id(&sse_events(&seen));
    assert_eq!(e.wait_terminal(id).await, ("settled".into(), None));

    // Regression: the client leaves while the provider holds the request without answering.
    // Dispatch intent is committed and the provider received it, so this may be charged: it
    // must be unresolved, never released without charge.
    let received = e.rec.total();
    let resp = e
        .send(e.request(
            "POST",
            &path,
            false,
            &[("idempotency-key", &key())],
            generate_body("wait [[hang]]", 16),
        ))
        .await;
    let mut stream = resp.into_body().into_data_stream();
    let first = String::from_utf8_lossy(&stream.next().await.unwrap().unwrap()).into_owned();
    let id = start_id(&sse_events(&first));
    for _ in 0..100 {
        if e.rec.total() > received {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(e.rec.total() > received, "provider never received the request");
    drop(stream);
    assert_eq!(
        e.wait_terminal(id).await,
        ("unresolved".into(), Some("client_disconnect".into()))
    );

    // Slow client: never reads, so the bounded buffer fills; the owner stops sending, reads the
    // provider to its end and settles, and the request records `slow_client`.
    let resp = e
        .send(e.request(
            "POST",
            &path,
            false,
            &[("idempotency-key", &key())],
            generate_body("[[long]]", 1000),
        ))
        .await;
    let held = resp.into_body();
    let mut tries = 0;
    let id: Uuid = loop {
        tries += 1;
        assert!(tries < 100, "slow client was never cancelled");
        let row: Option<Uuid> = sqlx::query_scalar(
            "SELECT p.request_id FROM paid_operations p JOIN resource_requests r ON r.id = p.request_id
              WHERE p.app_id = $1 AND p.state = 'settled' AND r.outcome = 'slow_client'",
        )
        .bind(&e.app)
        .fetch_optional(e.db())
        .await
        .unwrap();
        if let Some(id) = row {
            break id;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    drop(held);
    let (state, _) = e.op_state(id).await.unwrap();
    assert_eq!(state, "settled");
}

/// A client that leaves right after `start` still gets its request billed at the provider's
/// end-of-stream usage: the owner reads the stream to its end instead of stopping at the
/// estimate.
#[tokio::test]
async fn disconnect_after_start_settles_with_end_of_stream_usage() {
    let (e, res) = model_env(|_| {}).await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    let path = format!("/_mw/api/v1/models/{res}/generate");
    // 27 characters; the fixture reports ceil(27 / 4) = 7 input tokens and one output token per
    // word of "Fixture answer: one two three four", only after its last delta.
    let resp = e
        .send(e.request(
            "POST",
            &path,
            false,
            &[("idempotency-key", &key())],
            generate_body("one two three four [[slow]]", 16),
        ))
        .await;
    let mut stream = resp.into_body().into_data_stream();
    let first = String::from_utf8_lossy(&stream.next().await.unwrap().unwrap()).into_owned();
    let id = start_id(&sse_events(&first));
    drop(stream);
    assert_eq!(e.wait_terminal(id).await, ("settled".into(), None));
    let usage: (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT input_tokens, output_tokens FROM paid_operations WHERE request_id = $1")
            .bind(id)
            .fetch_one(e.db())
            .await
            .unwrap();
    assert_eq!(usage, (Some(7), Some(6)));
}

/// A stream cut after the provider reported usage holds at least that usage,
/// so the budget counts what the provider said it spent, not only the estimate.
#[tokio::test]
async fn cut_stream_keeps_reported_usage_above_the_estimate() {
    let (e, res) = model_env(|_| {}).await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    let path = format!("/_mw/api/v1/models/{res}/generate");
    // 400 mostly-letter ASCII characters: the hold is about 125 tokens; the fixture reports 400.
    let prompt = format!(
        "{} [[usage-then-fail]]",
        "x".repeat(400 - " [[usage-then-fail]]".len())
    );
    let (_, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            generate_body(&prompt, 16),
        )
        .await;
    let id = start_id(&sse_events(v.as_str().unwrap()));
    assert_eq!(
        e.op_state(id).await.unwrap(),
        ("unresolved".into(), Some("provider_error".into()))
    );
    let (tokens, cost): (i64, Option<i64>) =
        sqlx::query_as("SELECT est_tokens, est_cost_micros FROM paid_operations WHERE request_id = $1")
            .bind(id)
            .fetch_one(e.db())
            .await
            .unwrap();
    assert!(tokens >= 400, "hold {tokens} is below the reported usage");
    // Pricing is 1 micro-dollar per input token, so the cost hold follows the same rule.
    assert!(cost.is_some_and(|c| c >= 400), "cost hold {cost:?}");
}

#[tokio::test]
async fn ac09_restart_prune_late_settlement_and_reconciliation_preserve_obligations() {
    let (e, res) = model_env(|l| {
        l.idempotency_window_secs = 2;
        l.idempotency_future_skew_secs = 0;
    })
    .await;
    e.budget(1_000_000, None, 50).await;

    // Crash: a dispatched row from a dead process becomes unresolved at init, before serving.
    let crashed = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, resource_revision, operation, outcome)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', 'started')",
    )
    .bind(crashed).bind(&e.app).bind(e.user).bind(&res).execute(e.db()).await.unwrap();
    sqlx::query(
        "INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state, est_tokens)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', date_trunc('month', now())::date, 'dispatched', 50)",
    )
    .bind(crashed).bind(&e.app).bind(e.user).bind(&res).execute(e.db()).await.unwrap();
    // `init` marks every open row in the shared database; safe because `cargo test` runs test binaries one at a time.
    let _router = resources::init(e.kernel.clone()).await.unwrap();
    assert_eq!(
        e.op_state(crashed).await.unwrap(),
        ("unresolved".into(), Some("process_restart".into()))
    );
    // Its request row, left `started` by the dead process, is closed the same way.
    let (outcome, finished): (String, bool) =
        sqlx::query_as("SELECT outcome, finished_at IS NOT NULL FROM resource_requests WHERE id = $1")
            .bind(crashed)
            .fetch_one(e.db())
            .await
            .unwrap();
    assert_eq!(outcome, "process_restart");
    assert!(finished, "a closed request row has finished_at");

    // Late settlement through the owner: shutdown marks an in-flight stream unresolved, then
    // the provider reports usage. The owner settles the same obligation once; it is then no
    // longer reconcilable.
    let path = format!("/_mw/api/v1/models/{res}/generate");
    let resp = e
        .send(e.request(
            "POST",
            &path,
            false,
            &[("idempotency-key", &key())],
            generate_body("a b c d e [[slow]]", 16),
        ))
        .await;
    let mut stream = resp.into_body().into_data_stream();
    let mut seen = String::from_utf8_lossy(&stream.next().await.unwrap().unwrap()).into_owned();
    let late = start_id(&sse_events(&seen));
    while e.op_state(late).await.map(|s| s.0).as_deref() != Some("dispatched") {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    sqlx::query("UPDATE paid_operations SET state = 'unresolved', unresolved_reason = 'shutdown' WHERE request_id = $1")
        .bind(late)
        .execute(e.db())
        .await
        .unwrap();
    while let Some(chunk) = stream.next().await {
        seen.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
    }
    let events = sse_events(&seen);
    assert_eq!(events[events.len() - 2].1["state"], "settled", "{seen}");
    let usage = &events[events.len() - 2].1;
    let row: (String, i64, i64) = sqlx::query_as(
        "SELECT state, input_tokens, output_tokens FROM paid_operations WHERE request_id = $1",
    )
    .bind(late)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(
        json!([row.0, row.1, row.2]),
        json!(["settled", usage["input_tokens"], usage["output_tokens"]])
    );
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/operations/{late}/reconcile"),
            &[],
            json!({ "to": "released_no_charge", "reason": "double release attempt" }),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // A key past its window is refused even after its record is pruned.
    let k = key();
    let (s, _) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &k)],
            generate_body("remember me", 8),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let dispatched = e.rec.total();
    tokio::time::sleep(Duration::from_millis(7600)).await;
    resources::prune(&e.kernel).await;
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM idempotency_keys WHERE app_id = $1")
        .bind(&e.app)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!(kept, 0);
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &k)],
            generate_body("remember me", 8),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("key_expired"))
    );
    assert_eq!(e.rec.total(), dispatched);

    // Reconciliation: operator only, reason required, audited, once.
    let stuck = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, resource_revision, operation, outcome)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', 'started')",
    )
    .bind(stuck).bind(&e.app).bind(e.user).bind(&res).execute(e.db()).await.unwrap();
    sqlx::query(
        "INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state, est_tokens, unresolved_reason)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', date_trunc('month', now())::date, 'unresolved', 50, 'client_disconnect')",
    )
    .bind(stuck).bind(&e.app).bind(e.user).bind(&res).execute(e.db()).await.unwrap();
    let url = format!("/api/v1/admin/operations/{stuck}/reconcile");
    let body = json!({ "to": "released_no_charge", "reason": "provider console shows no request" });
    let not_operator = e.request("POST", &url, false, &[], body.clone());
    assert_eq!(e.send(not_operator).await.status(), StatusCode::FORBIDDEN);
    let (s, _) = e
        .call(
            "POST",
            &url,
            &[],
            json!({ "to": "released_no_charge", "reason": " " }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, v) = e.call("POST", &url, &[], body.clone()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(e.op_state(stuck).await.unwrap().0, "released_no_charge");
    let (s, _) = e.call("POST", &url, &[], body).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let audited: Vec<(String, Value)> = sqlx::query_as(
        "SELECT outcome, detail FROM audit_events WHERE action = 'operation.reconcile' AND target_id = $1 ORDER BY id",
    )
    .bind(stuck.to_string())
    .fetch_all(e.db())
    .await
    .unwrap();
    let outcomes: Vec<&str> = audited.iter().map(|(o, _)| o.as_str()).collect();
    assert_eq!(outcomes, ["refused", "success", "refused"]);
    assert_eq!(audited[1].1["reason"], "provider console shows no request");
}

/// Parse an SSE body into (event, data) pairs.
pub fn sse_events(text: &str) -> Vec<(String, Value)> {
    text.split("\n\n")
        .filter_map(|block| {
            let mut name = None;
            let mut data = None;
            for line in block.lines() {
                if let Some(n) = line
                    .strip_prefix("event: ")
                    .or_else(|| line.strip_prefix("event:"))
                {
                    name = Some(n.trim().to_owned());
                } else if let Some(d) = line.strip_prefix("data: ").or_else(|| line.strip_prefix("data:")) {
                    data = serde_json::from_str(d.trim()).ok();
                }
            }
            Some((name?, data.unwrap_or(Value::Null)))
        })
        .collect()
}
