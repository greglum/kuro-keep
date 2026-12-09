use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::gp_support::{json_of, setup};

/// A replayed `Idempotency-Key` answers 200 and closes its own row as `duplicate`: every breakdown
/// view counts the request, and neither an error nor a second charge.
#[tokio::test]
async fn idempotent_retry_counts_as_a_request_without_an_error_or_second_charge() {
    let h = setup().await;
    let auth = format!("Bearer {}", h.token);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let idem = format!("v1.{now}.breakdownretry01");
    let send = || {
        h.send(h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth), ("idempotency-key", &idem)],
            Some(json!({
                "model": h.model_id,
                "messages": [{ "role": "user", "content": "count me once" }],
                "max_tokens": 16
            })),
        ))
    };
    let views = || async {
        let path = format!("/api/v1/admin/usage/breakdown?days=7&app_id={}", h.app_id);
        let (s, v) = h.admin(Method::GET, &path, Value::Null).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        ["by_model", "by_key", "by_day"]
            .map(|name| {
                assert_eq!(v[name].as_array().map(Vec::len), Some(1), "{name}: {v}");
                (name, v[name][0].clone())
            })
            .into_iter()
            .chain([("summary", v["summary"].clone())])
            .collect::<Vec<_>>()
    };

    let (s0, b0) = send().await;
    assert_eq!(s0, StatusCode::OK, "{}", String::from_utf8_lossy(&b0));
    let original = views().await;
    let (s1, b1) = send().await;
    assert_eq!(s1, StatusCode::OK, "{}", String::from_utf8_lossy(&b1));
    assert_eq!(json_of(&b1)["duplicate"], true);

    let outcomes: Vec<String> =
        sqlx::query_scalar("SELECT outcome FROM resource_requests WHERE app_id = $1 ORDER BY started_at")
            .bind(&h.app_id)
            .fetch_all(&h.db)
            .await
            .expect("outcomes");
    assert_eq!(outcomes, ["ok", "duplicate"]);
    let charges: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM paid_operations WHERE app_id = $1")
        .bind(&h.app_id)
        .fetch_one(&h.db)
        .await
        .expect("charges");
    assert_eq!(charges, 1);

    for ((name, before), (_, after)) in original.into_iter().zip(views().await) {
        assert_eq!(
            (&before["requests"], &before["errors"]),
            (&json!(1), &json!(0)),
            "{name}"
        );
        assert_eq!(
            (&after["requests"], &after["errors"]),
            (&json!(2), &json!(0)),
            "{name}: {after}"
        );
        assert!(
            before["cost_micros"].as_i64().is_some_and(|c| c > 0),
            "{name}: {before}"
        );
        assert_eq!(after["cost_micros"], before["cost_micros"], "{name}");
        assert_eq!(after["settled_tokens"], before["settled_tokens"], "{name}");
    }
}
