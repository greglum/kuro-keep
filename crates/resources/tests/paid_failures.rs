#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Paid calls that end badly after dispatch: a generate stream cut by the model deadline, and
//! embed and decide callers that leave while the provider holds the request. Dispatch intent is
//! committed in each, so the owner must close the hold as `unresolved` (never released without
//! charge) and close the request row, whether or not the caller is still there. A reservation
//! left with no owner at all is closed by retention.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{
    Env,
    connections::{openai_server, sse},
    env, key, unique,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// The model deadline (and the provider read timeout) for every test here.
const MODEL_TIMEOUT_SECS: u64 = 2;

async fn ready() -> Env {
    let e = env(|l| {
        l.model_timeout_secs = MODEL_TIMEOUT_SECS;
        l.request_timeout_secs = 10;
    })
    .await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    e
}

/// The ledger row and the request row of one call, once the owner has closed them.
struct Closed {
    state: String,
    reason: Option<String>,
    op_finished: bool,
    est_tokens: i64,
    est_cost: Option<i64>,
    outcome: String,
    request_finished: bool,
}

async fn closed(e: &Env, id: Uuid) -> Closed {
    let (state, reason) = e.wait_terminal(id).await;
    let (op_finished, est_tokens, est_cost): (bool, i64, Option<i64>) = sqlx::query_as(
        "SELECT finished_at IS NOT NULL, est_tokens, est_cost_micros FROM paid_operations WHERE request_id = $1",
    )
    .bind(id)
    .fetch_one(e.db())
    .await
    .unwrap();
    // The request row closes just after the ledger row; give it a moment.
    for _ in 0..50 {
        let (outcome, request_finished): (String, bool) =
            sqlx::query_as("SELECT outcome, finished_at IS NOT NULL FROM resource_requests WHERE id = $1")
                .bind(id)
                .fetch_one(e.db())
                .await
                .unwrap();
        if outcome != "started" {
            return Closed {
                state,
                reason,
                op_finished,
                est_tokens,
                est_cost,
                outcome,
                request_finished,
            };
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("request {id} was never closed");
}

/// Send `body` to `path`, wait until the provider has received it, then drop the call as a
/// client that leaves would. Returns the request id of the call's paid operation on `res`.
async fn leave_after_dispatch(
    e: &Env,
    res: &str,
    path: &str,
    body: Value,
    received: impl Fn() -> bool,
) -> Uuid {
    let req = e.request("POST", path, false, &[("idempotency-key", &key())], body);
    let mut call = Box::pin(e.send(req));
    tokio::select! {
        biased;
        _ = &mut call => panic!("the hanging provider answered"),
        () = async {
            while !received() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => {}
    }
    drop(call);
    e.only_op(res).await
}

/// Dispatched and then left: the hold may be charged, so it is unresolved, never released. The
/// provider's read timeout and the model deadline are the same length, so either may end it.
fn assert_left_unresolved(c: &Closed) {
    assert_eq!(c.state, "unresolved", "dispatched work must not be released");
    let reason = c.reason.as_deref().unwrap_or_default();
    assert!(["deadline", "provider_error"].contains(&reason), "{reason}");
    assert!(c.op_finished, "the hold records when it ended");
    assert_eq!(c.outcome, "upstream_failed", "the request row is closed");
    assert!(c.request_finished);
}

/// A stream still sending when the model deadline passes ends `unresolved` for `deadline`. With
/// no usage reported yet, it holds the request's byte bound (input bytes and overheads, plus
/// the output cap) in place of the estimate, and the request is closed as `upstream_failed`.
#[tokio::test]
async fn a_generate_stream_cut_by_the_deadline_holds_its_bound_and_closes() {
    let e = ready().await;
    let res = unique("gen");
    e.create_resource(&res, "model", e.model_config(8)).await;
    e.grant(&res, "model.generate").await;
    // A delta every 150 ms for 100 words (15 s): reads never time out, so only the deadline
    // ends it, and the fixture sends usage only after its last delta.
    let (prompt, max_tokens) = ("[[slow]] [[long]]", 100_i64);
    let started = std::time::Instant::now();
    let (s, v) = e
        .call(
            "POST",
            &format!("/_mw/api/v1/models/{res}/generate"),
            &[("idempotency-key", &key())],
            json!({ "messages": [{ "role": "user", "content": prompt }], "max_tokens": max_tokens }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(MODEL_TIMEOUT_SECS),
        "ended after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "the stream ran past its deadline: {elapsed:?}"
    );
    let events = sse(v.as_str().unwrap());
    let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.first(), Some(&"start"), "{v}");
    assert!(names.contains(&"delta"), "the stream was cut mid-answer: {v}");
    assert_eq!(&names[names.len() - 2..], ["usage", "error"], "{v}");
    assert_eq!(events[names.len() - 2].1["state"], "unresolved");
    assert_eq!(events[names.len() - 1].1["code"], "upstream_failed");

    let id: Uuid = events[0].1["request_id"].as_str().unwrap().parse().unwrap();
    let c = closed(&e, id).await;
    assert_eq!(
        (c.state.as_str(), c.reason.as_deref()),
        ("unresolved", Some("deadline"))
    );
    assert!(c.op_finished, "the hold records when it ended");
    // One message: its bytes + 4, + 3 for the reply; then the output cap.
    let input_bound = prompt.len() as i64 + 4 + 3;
    assert_eq!(
        c.est_tokens,
        input_bound + max_tokens,
        "the hold is the byte bound"
    );
    // `model_config` pricing: 1 micro-dollar per input token, 2 per output token.
    assert_eq!(c.est_cost, Some(input_bound + 2 * max_tokens));
    assert_eq!(c.outcome, "upstream_failed");
    assert!(c.request_finished);
}

/// An embed caller that leaves after dispatch intent does not cancel the owner: the provider
/// call runs out, the hold ends `unresolved` and the request row is closed.
#[tokio::test]
async fn an_embed_whose_client_leaves_after_dispatch_still_closes_its_hold() {
    let e = ready().await;
    let res = unique("emb");
    e.create_resource(&res, "model", e.model_config(8)).await;
    e.grant(&res, "model.embed").await;
    let before = e.rec.total();
    let id = leave_after_dispatch(
        &e,
        &res,
        &format!("/_mw/api/v1/models/{res}/embed"),
        json!({ "inputs": ["wait [[hang]]"] }),
        || e.rec.total() > before,
    )
    .await;
    assert_left_unresolved(&closed(&e, id).await);
}

/// The same for decide, on an OpenAI-compatible connection whose fixture holds the request.
#[tokio::test]
async fn a_decision_whose_client_leaves_after_dispatch_still_closes_its_hold() {
    let e = ready().await;
    let (origin, rec) = openai_server().await;
    let connection = json!({ "id": unique("c-"), "display_name": "conn", "protocol": "openai_compatible",
                             "base_url": format!("{origin}/v1"), "allow_private_network": true });
    let (s, v) = e.create_connection(connection.clone()).await;
    assert_eq!(s, StatusCode::OK, "connection: {v}");
    let res = unique("dec");
    let cfg = json!({
        "connection": connection["id"],
        "decide": { "model": "fixture-chat", "output": { "kind": "label", "labels": ["spam", "ham"] } },
        "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 },
    });
    e.create_resource(&res, "model", cfg).await;
    e.grant(&res, "model.decide").await;
    let id = leave_after_dispatch(
        &e,
        &res,
        &format!("/_mw/api/v1/models/{res}/decide"),
        json!({ "input": "wait [[hang]]" }),
        || rec.total() > 0,
    )
    .await;
    assert_left_unresolved(&closed(&e, id).await);
}

/// A `reserved` hold with no owner (its request dropped after the reservation committed, before
/// the owner task started) was never sent, so retention releases it with no charge once older
/// than any owner's deadline; a fresh reservation is left alone.
#[tokio::test]
async fn retention_releases_an_ownerless_reservation() {
    let e = ready().await;
    let res = unique("orphan");
    e.create_resource(&res, "model", e.model_config(8)).await;
    let (stale, fresh) = (Uuid::now_v7(), Uuid::now_v7());
    for (id, age) in [(stale, 3600.0), (fresh, 0.0)] {
        sqlx::query(
            "WITH r AS (INSERT INTO resource_requests (id, app_id, principal_id, resource_id, resource_revision, operation, outcome)
                        VALUES ($1, $2, $3, $4, 1, 'model.generate', 'started'))
             INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state, est_tokens, reserved_at)
             VALUES ($1, $2, $3, $4, 1, 'model.generate', date_trunc('month', now())::date, 'reserved', 50, now() - make_interval(secs => $5))",
        )
        .bind(id).bind(&e.app).bind(e.user).bind(&res).bind(age).execute(e.db()).await.unwrap();
    }
    resources::prune(&e.kernel).await;
    assert_eq!(
        e.op_state(stale).await,
        Some(("released_no_charge".into(), Some("no_owner".into())))
    );
    assert_eq!(e.op_state(fresh).await, Some(("reserved".into(), None)));
}
