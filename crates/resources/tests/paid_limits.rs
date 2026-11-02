#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! The most a paid call can hold or spend: the bound an unresolved call holds, with or without
//! reported usage, the deployment's monthly model ceiling, and the period usage that reports
//! holds and spend. No test here reaches a provider;
//! the inline fixture answers.

mod common;

use axum::http::StatusCode;
use common::{Env, env, key, unique};
use serde_json::{Value, json};

async fn model_env(tune: impl FnOnce(&mut kernel::config::Limits)) -> (Env, String) {
    let e = env(tune).await;
    let res = unique("gen");
    // Pricing: 1 micro-dollar per input token, 2 per output token.
    e.create_resource(&res, "model", e.model_config(16)).await;
    e.grant(&res, "model.generate").await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    (e, res)
}

async fn generate(e: &Env, res: &str, prompt: &str, max_tokens: u32) -> (StatusCode, Value) {
    let body = json!({ "messages": [{ "role": "user", "content": prompt }], "max_tokens": max_tokens });
    let path = format!("/_mw/api/v1/models/{res}/generate");
    e.call("POST", &path, &[("idempotency-key", &key())], body).await
}

/// A call that ends unresolved with no reported usage holds the most it could bill: the input's
/// bytes (byte-level BPE never yields more tokens) plus overheads and the output cap, not the
/// estimate, which counts a run of four letters as one token.
#[tokio::test]
async fn unresolved_without_usage_holds_the_byte_bound() {
    let (e, res) = model_env(|_| {}).await;
    let prompt = format!("{} [[no-usage]]", "x".repeat(400 - " [[no-usage]]".len()));
    let (s, v) = generate(&e, &res, &prompt, 16).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let row: (String, Option<String>, i64, Option<i64>) = sqlx::query_as(
        "SELECT state, unresolved_reason, est_tokens, est_cost_micros FROM paid_operations
          WHERE resource_id = $1",
    )
    .bind(&res)
    .fetch_one(e.db())
    .await
    .unwrap();
    // 400 bytes, 4 for the message and 3 for the reply; 16 output tokens at 2 micro-dollars each.
    let input = 400 + 4 + 3;
    assert_eq!(
        row,
        (
            "unresolved".into(),
            Some("no_usage".into()),
            input + 16,
            Some(input + 16 * 2)
        )
    );
}

/// A stream cut after partial usage keeps both request bounds: neither a smaller input report
/// nor a smaller output report proves the final bill.
#[tokio::test]
async fn cut_after_usage_keeps_the_input_bound_and_output_cap() {
    let (e, res) = model_env(|_| {}).await;
    // The fixture reports one input token per character and a few output tokens, then fails.
    let prompt = format!(
        "{} [[usage-then-fail]]",
        "x".repeat(400 - " [[usage-then-fail]]".len())
    );
    let (s, v) = generate(&e, &res, &prompt, 64).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let row: (String, Option<String>, i64, Option<i64>) = sqlx::query_as(
        "SELECT state, unresolved_reason, est_tokens, est_cost_micros FROM paid_operations
          WHERE resource_id = $1",
    )
    .bind(&res)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "unresolved".into(),
            Some("provider_error".into()),
            407 + 64,
            Some(407 + 64 * 2)
        )
    );
}

/// An unresolved hold counts against the app's allowance until an operator reconciles it: the
/// next call, which fits the allowance on its own, is refused.
#[tokio::test]
async fn an_unresolved_hold_counts_against_the_next_reservation() {
    let (e, res) = model_env(|_| {}).await;
    e.budget(1_000, None, 50).await;
    let stuck = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, resource_revision, operation, outcome)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', 'started')",
    )
    .bind(stuck).bind(&e.app).bind(e.user).bind(&res).execute(e.db()).await.unwrap();
    sqlx::query(
        "INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state, est_tokens, unresolved_reason)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', date_trunc('month', now())::date, 'unresolved', 990, 'client_disconnect')",
    )
    .bind(stuck).bind(&e.app).bind(e.user).bind(&res).execute(e.db()).await.unwrap();
    // "hello world" with 8 output tokens holds 19 tokens: 1,009 with the unresolved 990.
    let (s, v) = generate(&e, &res, "hello world", 8).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("allowance_exhausted")),
        "{v}"
    );
    assert!(v["error"]["fix"].as_str().unwrap().contains("token_limit"), "{v}");
    assert_eq!(e.rec.total(), 0, "nothing sent");
}

/// An app's cost limit refuses a call whose cost hold would pass it, though tokens remain.
#[tokio::test]
async fn the_app_cost_limit_refuses_before_reserving() {
    let (e, res) = model_env(|_| {}).await;
    // "hello world" with 8 output tokens holds 11 input and 8 output tokens: 11 + 8 * 2 = 27.
    e.budget(1_000_000, Some(26), 50).await;
    let (s, v) = generate(&e, &res, "hello world", 8).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("allowance_exhausted")),
        "{v}"
    );
    assert!(
        v["error"]["fix"].as_str().unwrap().contains("cost_limit_micros"),
        "{v}"
    );
    let reserved: i64 = sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE resource_id = $1")
        .bind(&res)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!((reserved, e.rec.total()), (0, 0), "nothing reserved or sent");
}

/// The deployment's monthly model ceiling refuses a call the app's own allowance would admit.
/// One micro-dollar is below any priced call, whatever other tests have spent, so this holds
/// with other tests running against the same database.
#[tokio::test]
async fn the_deployment_ceiling_refuses_before_reserving() {
    let (e, res) = model_env(|l| l.model_monthly_cost_micros = Some(1)).await;
    let (s, v) = generate(&e, &res, "hello world", 8).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("allowance_exhausted")),
        "{v}"
    );
    let reserved: i64 = sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE resource_id = $1")
        .bind(&res)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!((reserved, e.rec.total()), (0, 0), "nothing reserved or sent");
}

/// This app's running settled totals for this period and the sums they stand for:
/// ((tokens, cost) from the totals, (tokens, cost) from the settled rows).
async fn settled_totals(e: &Env) -> ((i64, i64), (i64, i64)) {
    let (a, b, c, d) = sqlx::query_as(
        "SELECT COALESCE((SELECT settled_tokens FROM paid_app_period_totals
                           WHERE app_id = $1 AND period = date_trunc('month', now())::date), 0),
                COALESCE((SELECT settled_cost_micros FROM paid_app_period_totals
                           WHERE app_id = $1 AND period = date_trunc('month', now())::date), 0),
                COALESCE((SELECT SUM(COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0)) FROM paid_operations
                           WHERE app_id = $1 AND state = 'settled' AND period = date_trunc('month', now())::date), 0)::bigint,
                COALESCE((SELECT SUM(COALESCE(cost_micros, 0)) FROM paid_operations
                           WHERE app_id = $1 AND state = 'settled' AND period = date_trunc('month', now())::date), 0)::bigint",
    )
    .bind(&e.app)
    .fetch_one(e.db())
    .await
    .unwrap();
    ((a, b), (c, d))
}

/// The request id of `res`'s newest paid operation, once its owner task has finished.
async fn finished_op(e: &Env, res: &str) -> uuid::Uuid {
    let id = sqlx::query_scalar(
        "SELECT request_id FROM paid_operations WHERE resource_id = $1 ORDER BY reserved_at DESC LIMIT 1",
    )
    .bind(res)
    .fetch_one(e.db())
    .await
    .unwrap();
    e.wait_terminal(id).await;
    id
}

/// Settling and reconciling to `settled` each add the row's tokens and cost to the app's running
/// total for the period, in step with the settled rows it stands for.
#[tokio::test]
async fn the_settled_total_moves_with_settle_and_reconcile() {
    let (e, res) = model_env(|_| {}).await;
    let before = settled_totals(&e).await;
    let (s, v) = generate(&e, &res, "hello world", 8).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let settled = finished_op(&e, &res).await;
    assert_eq!(e.op_state(settled).await.unwrap().0, "settled");
    let (s, v) = generate(&e, &res, "hello [[no-usage]]", 8).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let stuck = finished_op(&e, &res).await;
    assert_eq!(e.op_state(stuck).await.unwrap().0, "unresolved");
    // 5 input and 5 output tokens at 1 and 2 micro-dollars: 15, derived from the pricing.
    let body =
        json!({ "to": "settled", "reason": "provider console", "input_tokens": 5, "output_tokens": 5 });
    let url = format!("/api/v1/admin/operations/{stuck}/reconcile");
    let (s, v) = e.call("POST", &url, &[], body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let mine: (i64, i64) = sqlx::query_as(
        "SELECT SUM(input_tokens + output_tokens)::bigint, SUM(cost_micros)::bigint
           FROM paid_operations WHERE resource_id = $1 AND state = 'settled'",
    )
    .bind(&res)
    .fetch_one(e.db())
    .await
    .unwrap();
    let after = settled_totals(&e).await;
    assert!(mine.1 > 15, "both calls settled with a cost: {mine:?}");
    let moved = |a: (i64, i64), b: (i64, i64)| (a.0 - b.0, a.1 - b.1);
    assert_eq!((moved(after.0, before.0), moved(after.1, before.1)), (mine, mine));
}

/// An app's settled usage this period counts against its allowance, read from its running total:
/// a call that fits next to the settled usage is admitted; one token or micro-dollar less room
/// refuses it.
#[tokio::test]
async fn settled_usage_counts_against_the_app_allowance() {
    let (e, res) = model_env(|_| {}).await;
    let (s, v) = generate(&e, &res, "hello world", 8).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let first = finished_op(&e, &res).await;
    assert_eq!(e.op_state(first).await.unwrap().0, "settled");
    let (tokens, cost): (i64, i64) = sqlx::query_as(
        "SELECT input_tokens + output_tokens, cost_micros FROM paid_operations WHERE request_id = $1",
    )
    .bind(first)
    .fetch_one(e.db())
    .await
    .unwrap();
    // "hello world" with 8 output tokens holds 19 tokens and 11 + 8 * 2 = 27 micro-dollars.
    for (budget, refused_by) in [
        ((tokens + 19 - 1, None), "token_limit"),
        ((1_000_000, Some(cost + 27 - 1)), "cost_limit_micros"),
    ] {
        e.budget(budget.0, budget.1, 50).await;
        let (s, v) = generate(&e, &res, "hello world", 8).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (StatusCode::TOO_MANY_REQUESTS, Some("allowance_exhausted")),
            "{v}"
        );
        assert!(v["error"]["fix"].as_str().unwrap().contains(refused_by), "{v}");
    }
    e.budget(tokens + 19, Some(cost + 27), 50).await;
    let (s, v) = generate(&e, &res, "hello world", 8).await;
    assert_eq!(s, StatusCode::OK, "the call fits next to the settled usage: {v}");
    assert_eq!(e.rec.total(), 2, "only the fitting calls were sent");
}

/// Removes the ceiling tests' ledger rows from earlier or current runs, and their usage from the
/// totals, so their large prices never reach a later run's ceiling.
async fn forget_ceiling_rows(e: &Env) {
    sqlx::query(
        "WITH gone AS (DELETE FROM paid_operations WHERE resource_id LIKE 'ceiling-total-%'
                       RETURNING app_id, period, state, input_tokens, output_tokens, cost_micros),
              used AS (SELECT app_id, period,
                              SUM(COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0))::bigint AS n,
                              SUM(COALESCE(cost_micros, 0))::bigint AS c
                         FROM gone WHERE state = 'settled' GROUP BY app_id, period)
         UPDATE paid_app_period_totals t
            SET settled_tokens = GREATEST(t.settled_tokens - used.n, 0),
                settled_cost_micros = GREATEST(t.settled_cost_micros - used.c, 0)
           FROM used WHERE t.app_id = used.app_id AND t.period = used.period",
    )
    .execute(e.db())
    .await
    .unwrap();
}

/// The ceiling counts unresolved holds and settled cost, which it reads from the apps' running
/// totals: a call that fits on its own is refused next to an unresolved hold of one call's cost,
/// and once an earlier call has settled. One token costs 10^10 micro-dollars, so the 10^9 left
/// over is more than every other test spends. Both cases share one test because the ceiling
/// counts every app's rows: two tests with these prices would refuse each other's calls.
#[tokio::test]
async fn the_deployment_ceiling_counts_unresolved_holds_and_settled_cost() {
    const PER_TOKEN: i64 = 10_000_000_000;
    // "hello world" with 8 output tokens holds 11 input and 8 output tokens.
    let hold = 19 * PER_TOKEN;
    let e = env(|l| l.model_monthly_cost_micros = Some((hold + 1_000_000_000) as u64)).await;
    forget_ceiling_rows(&e).await;
    let res = unique("ceiling-total-");
    let mut config = e.model_config(16);
    config["pricing"] = json!({ "input_micros_per_mtok": PER_TOKEN * 1_000_000, "output_micros_per_mtok": PER_TOKEN * 1_000_000 });
    e.create_resource(&res, "model", config).await;
    e.grant(&res, "model.generate").await;
    e.budget(1_000_000, None, 50).await;

    let stuck = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, resource_revision, operation, outcome)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', 'started')",
    )
    .bind(stuck).bind(&e.app).bind(e.user).bind(&res).execute(e.db()).await.unwrap();
    sqlx::query(
        "INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state, est_tokens, est_cost_micros, unresolved_reason)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', date_trunc('month', now())::date, 'unresolved', 1, $5, 'client_disconnect')",
    )
    .bind(stuck).bind(&e.app).bind(e.user).bind(&res).bind(hold).execute(e.db()).await.unwrap();
    let (s, v) = generate(&e, &res, "hello world", 8).await;
    forget_ceiling_rows(&e).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("allowance_exhausted")),
        "an unresolved hold counts: {v}"
    );
    assert!(
        v["error"]["fix"]
            .as_str()
            .unwrap()
            .contains("model_monthly_cost_micros"),
        "{v}"
    );
    assert_eq!(e.rec.total(), 0, "nothing sent next to the unresolved hold");

    let (s, v) = generate(&e, &res, "hello world", 8).await;
    assert_eq!(s, StatusCode::OK, "the first call fits: {v}");
    let first = finished_op(&e, &res).await;
    assert_eq!(e.op_state(first).await.unwrap().0, "settled");
    let (s, v) = generate(&e, &res, "hello world", 8).await;
    forget_ceiling_rows(&e).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("allowance_exhausted")),
        "{v}"
    );
    assert_eq!(e.rec.total(), 1, "only the first call was sent");
}

/// One ledger row and its request row for `app`: (period, state, est/input/output tokens, cost).
type Ledger<'a> = (time::Date, &'a str, (i64, Option<i64>, Option<i64>), Option<i64>);

async fn ledger_row(e: &Env, app: &str, (period, state, tokens, cost): Ledger<'_>) {
    let id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, operation, outcome)
         VALUES ($1, $2, $3, 'r', 'model.generate', 'ok')",
    )
    .bind(id)
    .bind(app)
    .bind(e.user)
    .execute(e.db())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation,
                                      period, state, est_tokens, input_tokens, output_tokens, cost_micros)
         VALUES ($1, $2, $3, 'r', 1, 'model.generate', $4, $5, $6, $7, $8, $9)",
    )
    .bind(id)
    .bind(app)
    .bind(e.user)
    .bind(period)
    .bind(state)
    .bind(tokens.0)
    .bind(tokens.1)
    .bind(tokens.2)
    .bind(cost)
    .execute(e.db())
    .await
    .unwrap();
}

/// Usage counts this period's settled rows and open or unresolved holds from any period, per
/// app: the app route reads one app, the operator list reads every app in one query.
#[tokio::test]
async fn usage_sums_this_periods_settled_rows_and_every_open_hold_per_app() {
    let e = env(|_| {}).await;
    e.budget(1000, Some(5000), 3).await;
    let this = time::OffsetDateTime::now_utc().date().replace_day(1).unwrap();
    let prev = (this - time::Duration::days(1)).replace_day(1).unwrap();
    for row in [
        (this, "settled", (10, Some(3), Some(4)), Some(100)),
        (this, "settled", (10, Some(5), None), Some(7)),
        (prev, "settled", (10, Some(50), Some(50)), Some(999)),
        (this, "reserved", (11, None, None), None),
        (prev, "dispatched", (13, None, None), None),
        (prev, "unresolved", (17, None, None), None),
        (this, "unresolved", (19, None, None), None),
        (this, "released_no_charge", (23, None, None), None),
    ] {
        ledger_row(&e, &e.app, row).await;
    }
    let expect = |app: &str, limits: [Value; 3], sums: [i64; 5]| {
        let [token_limit, cost_limit, max_concurrent] = limits;
        json!({ "app_id": app, "period": this.to_string(), "token_limit": token_limit,
                "cost_limit_micros": cost_limit, "max_concurrent": max_concurrent,
                "settled_tokens": sums[0], "settled_cost_micros": sums[1], "open_tokens": sums[2],
                "unresolved_tokens": sums[3], "unresolved_count": sums[4] })
    };
    let (s, own) = e.call("GET", "/_mw/api/v1/usage", &[], Value::Null).await;
    assert_eq!(s, StatusCode::OK, "{own}");
    let budget = [json!(1000), json!(5000), json!(3)];
    assert_eq!(own, expect(&e.app, budget, [12, 107, 24, 36, 2]));

    // Two apps that sort before the harness apps, so the operator list (at most 200) holds them.
    let others = [unique("aa-usage-"), unique("aa-usage-")];
    for app in &others {
        sqlx::query("INSERT INTO apps (id, display_name) VALUES ($1, 'Usage')")
            .bind(app)
            .execute(e.db())
            .await
            .unwrap();
    }
    ledger_row(&e, &others[0], (this, "settled", (5, Some(1), Some(1)), Some(1))).await;
    let (s, all) = e.call("GET", "/api/v1/admin/usage", &[], Value::Null).await;
    assert_eq!(s, StatusCode::OK, "{all}");
    let item = |app: &str| {
        let items = all["items"].as_array().unwrap();
        items.iter().find(|i| i["app_id"] == app).cloned()
    };
    let none = || [Value::Null, Value::Null, Value::Null];
    assert_eq!(
        item(&others[0]),
        Some(expect(&others[0], none(), [2, 1, 0, 0, 0]))
    );
    assert_eq!(
        item(&others[1]),
        Some(expect(&others[1], none(), [0, 0, 0, 0, 0]))
    );
    for sql in [
        "DELETE FROM paid_operations WHERE app_id = ANY($1)",
        "DELETE FROM resource_requests WHERE app_id = ANY($1)",
        "DELETE FROM apps WHERE id = ANY($1)",
    ] {
        sqlx::query(sql).bind(&others[..]).execute(e.db()).await.unwrap();
    }
}
