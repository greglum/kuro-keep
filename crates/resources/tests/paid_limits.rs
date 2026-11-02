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

/// This period's running settled total and the sum it stands for. Other tests' fixtures insert
/// settled rows directly, so callers compare changes, not the two values.
async fn settled_totals(e: &Env) -> (i64, i64) {
    sqlx::query_as(
        "SELECT COALESCE((SELECT settled_cost_micros FROM paid_period_totals
                           WHERE period = date_trunc('month', now())::date), 0),
                COALESCE((SELECT SUM(COALESCE(cost_micros, 0)) FROM paid_operations
                           WHERE state = 'settled' AND period = date_trunc('month', now())::date), 0)::bigint",
    )
    .fetch_one(e.db())
    .await
    .unwrap()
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

/// Settling and reconciling to `settled` each add the row's cost to the period's running total,
/// in step with the settled rows it stands for.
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
    let mine: i64 = sqlx::query_scalar(
        "SELECT SUM(cost_micros)::bigint FROM paid_operations WHERE resource_id = $1 AND state = 'settled'",
    )
    .bind(&res)
    .fetch_one(e.db())
    .await
    .unwrap();
    let after = settled_totals(&e).await;
    assert!(mine > 15, "both calls settled with a cost: {mine}");
    assert_eq!((after.0 - before.0, after.1 - before.1), (mine, mine));
}

/// Removes this test's ledger rows from earlier or current runs, and their cost from the totals,
/// so its large prices never reach a later run's ceiling.
async fn forget_ceiling_rows(e: &Env) {
    sqlx::query(
        "WITH gone AS (DELETE FROM paid_operations WHERE resource_id LIKE 'ceiling-total-%'
                       RETURNING period, state, cost_micros),
              cost AS (SELECT period, SUM(COALESCE(cost_micros, 0))::bigint AS c FROM gone
                        WHERE state = 'settled' GROUP BY period)
         UPDATE paid_period_totals t SET settled_cost_micros = GREATEST(t.settled_cost_micros - cost.c, 0)
           FROM cost WHERE t.period = cost.period",
    )
    .execute(e.db())
    .await
    .unwrap();
}

/// The ceiling counts settled cost, which it reads from the period's running total: a call that
/// fits next to every open hold no longer fits once an earlier call has settled. One token costs
/// 10^10 micro-dollars, so the 10^9 left over is more than every other test spends.
#[tokio::test]
async fn the_deployment_ceiling_counts_settled_cost() {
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
