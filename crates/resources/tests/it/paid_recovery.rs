use axum::http::StatusCode;
use futures::StreamExt;
use serde_json::json;
use uuid::Uuid;

use crate::common::{env, key, unique};

#[tokio::test]
async fn ac09_crash_recovery_holds_recovery_bound_and_strips_internal_fields() {
    let e = env(|l| l.model_timeout_secs = 10).await;
    let res = unique("gen");
    e.create_resource(&res, "model", e.model_config(16)).await;
    e.grant(&res, "model.generate").await;
    // Admission estimate is ~129 tokens / ~145 micros while recovery bound is ~432 / ~448.
    e.budget(200, Some(250), 50).await;
    let path = format!("/_mw/api/v1/models/{res}/generate");
    let resp = e
        .send(e.request(
            "POST",
            &path,
            false,
            &[("idempotency-key", &key())],
            json!({
                "messages": [{ "role": "user", "content": format!("{} [[hang]]", "a".repeat(400)) }],
                "max_tokens": 16
            }),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.into_body().into_data_stream();
    let first = String::from_utf8_lossy(&stream.next().await.unwrap().unwrap()).into_owned();
    assert!(first.contains("event: start"), "{first}");

    crate::common::until(|| async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM paid_operations WHERE app_id = $1 AND state = 'dispatched'",
        )
        .bind(&e.app)
        .fetch_one(e.db())
        .await
        .unwrap()
            == 1
    })
    .await;
    let id: Uuid = sqlx::query_scalar(
        "SELECT request_id FROM paid_operations WHERE app_id = $1 AND state = 'dispatched'",
    )
    .bind(&e.app)
    .fetch_one(e.db())
    .await
    .unwrap();
    let (est_t, est_c, rec_t, rec_c): (i64, Option<i64>, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT est_tokens, est_cost_micros, recovery_tokens, recovery_cost_micros
               FROM paid_operations WHERE request_id = $1",
    )
    .bind(id)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert!(est_t + 20 <= 200 && est_c.unwrap() + 20 <= 250);
    assert!(rec_t.unwrap() > 200 && rec_c.unwrap() > 250);

    let (_r2, _h2) = resources::init(e.kernel.clone()).await.unwrap();
    drop(stream);

    let (st, reason, after_t, after_c): (String, Option<String>, i64, Option<i64>) = sqlx::query_as(
        "SELECT state, unresolved_reason, est_tokens, est_cost_micros
               FROM paid_operations WHERE request_id = $1",
    )
    .bind(id)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(
        (st.as_str(), reason.as_deref(), after_t, after_c),
        ("unresolved", Some("process_restart"), rec_t.unwrap(), rec_c)
    );

    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            json!({ "messages": [{ "role": "user", "content": "hi" }], "max_tokens": 1 }),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("allowance_exhausted"))
    );

    e.budget(10_000, Some(250), 50).await;
    let (cost_s, cost_v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            json!({ "messages": [{ "role": "user", "content": "hi" }], "max_tokens": 1 }),
        )
        .await;
    assert_eq!(
        (cost_s, cost_v["error"]["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("allowance_exhausted"))
    );

    let (ops_s, ops_v) = e
        .call("GET", "/api/v1/admin/operations?state=unresolved", &[], json!({}))
        .await;
    assert_eq!(ops_s, StatusCode::OK);
    let op = ops_v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["request_id"] == id.to_string())
        .unwrap();
    assert!(op.get("recovery_tokens").is_none() && op.get("recovery_cost_micros").is_none());
}
