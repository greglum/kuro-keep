#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! The period usage that reports holds and spend, for one app and for the operator list.

mod common;

use axum::http::StatusCode;
use common::{Env, env, unique};
use serde_json::{Value, json};

/// One ledger row and its request row for `app`: (period, state, est/input/output tokens, cost).
/// The cost is the row's estimate, and the recorded charge once settled.
/// A settled row is written `unresolved`, then settled by the operator reconcile route, so the
/// running total moves through the ledger's own write path.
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
    let settled = state == "settled";
    sqlx::query(
        "INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision, operation,
                                      period, state, est_tokens, input_tokens, output_tokens, est_cost_micros)
         VALUES ($1, $2, $3, 'r', 1, 'model.generate', $4, $5, $6, $7, $8, $9)",
    )
    .bind(id)
    .bind(app)
    .bind(e.user)
    .bind(period)
    .bind(if settled { "unresolved" } else { state })
    .bind(tokens.0)
    .bind(tokens.1.filter(|_| !settled))
    .bind(tokens.2.filter(|_| !settled))
    .bind(cost)
    .execute(e.db())
    .await
    .unwrap();
    if settled {
        let body = json!({ "to": "settled", "reason": "usage test", "input_tokens": tokens.1,
                           "output_tokens": tokens.2, "cost_micros": cost });
        let url = format!("/api/v1/admin/operations/{id}/reconcile");
        let (s, v) = e.call("POST", &url, &[], body).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
}

/// Usage counts this period's settled rows and open or unresolved holds from any period, tokens
/// and cost, per app: the app route reads one app, the operator list reads every app in one query.
#[tokio::test]
async fn usage_sums_this_periods_settled_rows_and_every_open_hold_per_app() {
    let e = env(|_| {}).await;
    e.budget(1000, Some(5000), 3).await;
    let this = time::OffsetDateTime::now_utc().date().replace_day(1).unwrap();
    let prev = (this - time::Duration::days(1)).replace_day(1).unwrap();
    for row in [
        (this, "settled", (10, Some(3), Some(4)), Some(100)),
        (this, "settled", (10, Some(5), Some(0)), Some(7)),
        (prev, "settled", (10, Some(50), Some(50)), Some(999)),
        (this, "reserved", (11, None, None), None),
        (prev, "dispatched", (13, None, None), Some(1_000)),
        (prev, "unresolved", (17, None, None), Some(500)),
        (this, "unresolved", (19, None, None), None),
        (this, "released_no_charge", (23, None, None), Some(9_000)),
        // A fixed-price managed search holds cost and no tokens.
        (this, "reserved", (0, None, None), Some(3_500)),
    ] {
        ledger_row(&e, &e.app, row).await;
    }
    let expect = |app: &str, limits: [Value; 3], sums: [i64; 6]| {
        let [token_limit, cost_limit, max_concurrent] = limits;
        json!({ "app_id": app, "period": this.to_string(), "token_limit": token_limit,
                "cost_limit_micros": cost_limit, "max_concurrent": max_concurrent,
                "settled_tokens": sums[0], "settled_cost_micros": sums[1], "open_tokens": sums[2],
                "unresolved_tokens": sums[3], "unresolved_count": sums[4],
                "held_cost_micros": sums[5] })
    };
    let (s, own) = e.call("GET", "/_mw/api/v1/usage", &[], Value::Null).await;
    assert_eq!(s, StatusCode::OK, "{own}");
    let budget = [json!(1000), json!(5000), json!(3)];
    // The holds alone equal the 5,000 cost limit.
    assert_eq!(own, expect(&e.app, budget, [12, 107, 24, 36, 2, 5_000]));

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
        Some(expect(&others[0], none(), [2, 1, 0, 0, 0, 0]))
    );
    assert_eq!(
        item(&others[1]),
        Some(expect(&others[1], none(), [0, 0, 0, 0, 0, 0]))
    );
    for sql in [
        "DELETE FROM paid_operations WHERE app_id = ANY($1)",
        "DELETE FROM paid_app_period_totals WHERE app_id = ANY($1)",
        "DELETE FROM resource_requests WHERE app_id = ANY($1)",
        "DELETE FROM apps WHERE id = ANY($1)",
    ] {
        sqlx::query(sql).bind(&others[..]).execute(e.db()).await.unwrap();
    }
}
