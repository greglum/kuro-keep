//! Paid calls that end badly after dispatch: a generate stream cut by the model deadline, and
//! embed and decide callers that leave while the provider holds the request. Dispatch intent is
//! committed in each, so the owner must close the hold as `unresolved` (never released without
//! charge) and close the request row, whether or not the caller is still there. A reservation
//! left with no owner at all is closed by retention.

use std::time::Duration;

use crate::common::{
    Env,
    connections::{openai_server, sse},
    env, key, unique,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

/// The model deadline (and the provider read timeout) for every test here.
const MODEL_TIMEOUT_SECS: u64 = 1;

async fn ready() -> Env {
    ready_with(|_| {}).await
}

async fn ready_with(tune: impl FnOnce(&mut kernel::config::Limits)) -> Env {
    let e = env(|l| {
        l.model_timeout_secs = MODEL_TIMEOUT_SECS;
        l.request_timeout_secs = 10;
        tune(l);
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
    assert_eq!(s, StatusCode::CREATED, "connection: {v}");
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
/// than any owner's deadline. A hold just inside that window may still have a live owner waiting
/// for a provider slot, so it is left alone.
#[tokio::test]
async fn retention_releases_an_ownerless_reservation() {
    // Terms of 120, 60 and 60 s, so leaving any one out of the window puts it below `fresh`'s age.
    let e = ready_with(|l| {
        l.request_timeout_secs = 120;
        l.model_timeout_secs = 60;
    })
    .await;
    let res = unique("orphan");
    e.create_resource(&res, "model", e.model_config(8)).await;
    // The window `resources::prune` uses: the request and model timeouts, plus 60 s (240 s here).
    let l = &e.kernel.config.limits;
    let window = (l.request_timeout_secs + l.model_timeout_secs + 60) as f64;
    let (stale, fresh) = (Uuid::now_v7(), Uuid::now_v7());
    // 30 s either side of the edge, so a slow test run cannot move a row across it.
    for (id, age) in [(stale, window + 30.0), (fresh, window - 30.0)] {
        sqlx::query(
            "WITH r AS (INSERT INTO resource_requests (id, app_id, principal_id, resource_id, resource_revision, operation, outcome)
                        VALUES ($1, $2, $3, $4, 1, 'model.generate', 'started'))
             INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state, est_tokens, reserved_at)
             VALUES ($1, $2, $3, $4, 1, 'model.generate', date_trunc('month', now())::date, 'reserved', 50, now() - make_interval(secs => $5))",
        )
        .bind(id).bind(&e.app).bind(e.user).bind(&res).bind(age).execute(e.db()).await.unwrap();
    }
    resources::prune(&e.kernel).await;
    assert_eq!(e.op_state(stale).await, Some(("released_no_charge".into(), None)));
    assert_eq!(e.op_state(fresh).await, Some(("reserved".into(), None)));
}

/// An owner that waited for a provider slot until retention released its hold finds no
/// `reserved` row at dispatch: the call is refused as a conflict, nothing is sent, and the
/// released row is left as retention closed it.
#[tokio::test]
async fn a_late_owner_cannot_dispatch_a_hold_retention_released() {
    // Long deadlines: the busy call keeps the only slot until the test releases its provider
    // request, so the sweep below has no clock to beat.
    let e = ready_with(|l| {
        l.model_max_concurrency = 1;
        l.model_timeout_secs = 30;
        l.request_timeout_secs = 40;
    })
    .await;
    let (busy, late) = (unique("busy"), unique("late"));
    for res in [&busy, &late] {
        e.create_resource(res, "model", e.model_config(8)).await;
        e.grant(res, "model.embed").await;
    }
    let before = e.rec.total();
    // The provider holds this call, and its owner keeps the only slot until the test releases it.
    leave_after_dispatch(
        &e,
        &busy,
        &format!("/_mw/api/v1/models/{busy}/embed"),
        json!({ "inputs": ["wait [[hang]]"] }),
        || e.rec.total() > before,
    )
    .await;
    let (path, idem) = (format!("/_mw/api/v1/models/{late}/embed"), key());
    let headers = [("idempotency-key", idem.as_str())];
    let call = e.call("POST", &path, &headers, json!({ "inputs": ["hello"] }));
    let sweep = async {
        let mut tries = 0;
        let id = loop {
            tries += 1;
            assert!(tries <= 500, "the second call never reserved");
            let reserved: Option<Uuid> = sqlx::query_scalar(
                "SELECT request_id FROM paid_operations WHERE resource_id = $1 AND state = 'reserved'",
            )
            .bind(&late)
            .fetch_optional(e.db())
            .await
            .unwrap();
            if let Some(id) = reserved {
                break id;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        sqlx::query(
            "UPDATE paid_operations SET reserved_at = now() - interval '1 hour' WHERE request_id = $1",
        )
        .bind(id)
        .execute(e.db())
        .await
        .unwrap();
        resources::prune(&e.kernel).await;
        let released = e.op_state(id).await;
        assert_eq!(
            released.as_ref().map(|(state, _)| state.as_str()),
            Some("released_no_charge"),
            "retention released the waiting hold"
        );
        // Only now does the busy call answer and free the slot the late owner waits for.
        e.rec.release_hung();
        (id, released)
    };
    let ((s, v), (id, released)) = tokio::join!(call, sweep);
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(e.rec.total(), before + 1, "the late call was never sent");
    assert_eq!(e.op_state(id).await, released, "the released row is unchanged");
}

#[tokio::test]
async fn abort_startup_skips_db_and_shutdown_bounds_unresolved_mark() {
    let e = ready().await;
    let (_router, handle) = resources::init(e.kernel.clone()).await.expect("init");
    let mut lock_tx = e.kernel.db.begin().await.expect("lock tx");
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *lock_tx)
        .await
        .expect("blocker pid");
    sqlx::query("LOCK TABLE paid_operations IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock_tx)
        .await
        .expect("lock paid_operations");

    let abort_start = std::time::Instant::now();
    handle.abort_startup(Duration::from_secs(5)).await;
    assert!(abort_start.elapsed() < Duration::from_secs(1));

    let short_start = std::time::Instant::now();
    handle.shutdown(Duration::from_millis(150)).await;
    assert!(short_start.elapsed() < Duration::from_secs(1));

    let shutdown_start = std::time::Instant::now();
    let shutdown_handle = handle.clone();
    let mut shutdown_task = tokio::spawn(async move {
        shutdown_handle.shutdown(Duration::from_secs(1)).await;
    });

    let block_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_stat_activity
                  WHERE datname = current_database()
                    AND $1 = ANY(pg_blocking_pids(pid))
                    AND query LIKE '%paid_operations%'
             )",
        )
        .bind(blocker_pid)
        .fetch_one(&e.kernel.db)
        .await
        .expect("poll blocked shutdown reconciliation");
        if blocked {
            break;
        }
        assert!(
            tokio::time::Instant::now() < block_deadline,
            "shutdown reconciliation never blocked on paid_operations table lock"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    tokio::time::timeout(Duration::from_secs(2), &mut shutdown_task)
        .await
        .expect("bounded shutdown completes")
        .expect("shutdown task joined");
    assert!(shutdown_start.elapsed() < Duration::from_secs(2));

    // Keep lock_tx held while confirming PostgreSQL stopped the reconciliation query.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let active: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND pid <> pg_backend_pid() \
             AND $1 = ANY(pg_blocking_pids(pid)) \
             AND query LIKE '%paid_operations%'",
        )
        .bind(blocker_pid)
        .fetch_one(&e.kernel.db)
        .await
        .expect("poll active queries");
        if active == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "shutdown reconciliation query remained blocked after shutdown returned"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    lock_tx.rollback().await.expect("unlock");
}
