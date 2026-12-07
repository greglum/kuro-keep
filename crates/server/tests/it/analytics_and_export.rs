//! Real-Postgres end-to-end tests for Wave 9 operator telemetry (`p50_ms`, `p95_ms`, `by_day`,
//! `summary`, Prometheus duration/thread metrics) and CSRF-protected, formula-safe, audited CSV
//! exports (`POST /api/v1/admin/requests/export`, `POST /api/v1/admin/audit/export`).

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::gp_support::{CSRF, Harness, json_of, setup};

async fn admin_raw(
    h: &Harness,
    method: Method,
    path: &str,
    with_csrf: bool,
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, &h.mgmt_host)
        .header(header::ORIGIN, format!("http://{}", h.mgmt_host))
        .header("sec-fetch-site", "same-origin")
        .header(header::COOKIE, &h.op_cookie);
    if with_csrf {
        b = b.header("x-csrf-token", CSRF);
    }
    let req = if let Some(val) = body {
        b.header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(val.to_string()))
            .expect("req")
    } else {
        b.body(Body::empty()).expect("req")
    };
    let resp = h.router.clone().oneshot(req).await.expect("infallible");
    let status = resp.status();
    let headers = resp.headers().clone();
    let text =
        String::from_utf8(to_bytes(resp.into_body(), 1 << 22).await.expect("body").to_vec()).expect("utf8");
    (status, headers, text)
}

#[tokio::test]
async fn usage_breakdown_percentiles_prometheus_metrics_and_csv_exports() {
    let h = setup().await;

    // Issue a virtual API key and run two governed completions so breakdown, daily rollups,
    // latency percentiles, and CSV exports have real settled traffic.
    let (ks, kv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            json!({
                "name": "analytics-key",
                "app_id": h.app_id,
                "principal_id": h.user_id
            }),
        )
        .await;
    assert_eq!(ks, StatusCode::CREATED, "{kv}");
    let api_key = kv["token"].as_str().expect("token").to_owned();
    let path = "/api/v1/admin/usage/breakdown?days=7";
    let scoped_path = format!("{path}&app_id={}", h.app_id);
    let (status, idle) = h.admin(Method::GET, &scoped_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{idle}");
    assert_eq!(
        idle["summary"],
        json!({
            "requests": 0, "ok_requests": 0, "errors": 0, "settled_tokens": 0,
            "cost_micros": 0, "p50_ms": null, "p95_ms": null
        })
    );
    for field in ["by_model", "by_day", "guardrail_hits"] {
        assert_eq!(idle[field], json!([]), "{field}");
    }
    let idle_key = idle["by_key"]
        .as_array()
        .expect("by_key array")
        .iter()
        .find(|key| key["name"] == "analytics-key")
        .expect("idle key");
    for field in [
        "requests",
        "errors",
        "settled_tokens",
        "cost_micros",
        "p50_ms",
        "p95_ms",
    ] {
        assert_eq!(idle_key.get(field), idle["summary"].get(field), "{field}");
    }

    for i in 0..2 {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions")
            .header(header::HOST, &h.app_host)
            .header(header::AUTHORIZATION, format!("Bearer {api_key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "model": h.model_id,
                    "messages": [{ "role": "user", "content": format!("hello analytics {i}") }],
                    "max_tokens": 16
                })
                .to_string(),
            ))
            .expect("chat req");
        let resp = h.router.clone().oneshot(req).await.expect("infallible");
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    }

    // 1. Enriched usage breakdown: summary, p50_ms, p95_ms, ok_requests, and by_day.
    let (bs, bv) = h.admin(Method::GET, &scoped_path, Value::Null).await;
    assert_eq!(bs, StatusCode::OK, "{bv}");
    assert_eq!(bv["window_days"], 7);
    assert_eq!(bv["summary"]["requests"], 2);
    assert_eq!(bv["summary"]["ok_requests"], 2);
    assert_eq!(bv["summary"]["errors"], 0);
    assert!(bv["summary"]["p50_ms"].as_i64().is_some(), "{bv}");
    assert!(bv["summary"]["p95_ms"].as_i64().is_some(), "{bv}");
    assert!(bv["summary"]["settled_tokens"].as_i64().unwrap_or(0) > 0, "{bv}");

    let model_row = bv["by_model"]
        .as_array()
        .and_then(|arr| arr.iter().find(|r| r["resource_id"] == h.model_id))
        .expect("model row");
    assert_eq!(model_row["requests"], 2);
    assert_eq!(model_row["ok_requests"], 2);
    assert!(model_row["p50_ms"].as_i64().is_some());
    assert!(model_row["p95_ms"].as_i64().is_some());

    let key_row = bv["by_key"]
        .as_array()
        .and_then(|arr| arr.iter().find(|r| r["name"] == "analytics-key"))
        .expect("key row");
    assert_eq!(key_row["requests"], 2);
    assert!(key_row["p50_ms"].as_i64().is_some());
    assert!(key_row["p95_ms"].as_i64().is_some());

    let by_day = bv["by_day"].as_array().expect("by_day array");
    assert_eq!(by_day.len(), 1, "{bv}");
    assert_eq!(by_day[0]["requests"], 2);
    let (status, all) = h.admin(Method::GET, path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all, bv);
    let (_, other) = h
        .admin(Method::GET, &format!("{path}&app_id=missing-app"), Value::Null)
        .await;
    assert_eq!(other["summary"], idle["summary"]);

    // 2. Prometheus metrics include retained-window duration gauges and stored threads gauge.
    let (ms, _mh, metrics_text) = admin_raw(&h, Method::GET, "/api/v1/admin/metrics", false, None).await;
    assert_eq!(ms, StatusCode::OK);
    assert!(
        metrics_text.contains("# TYPE kurokeep_request_duration_ms_sum gauge")
            && metrics_text.contains("# TYPE kurokeep_request_duration_ms_count gauge")
            && metrics_text.contains("kurokeep_request_duration_ms_sum{")
            && metrics_text.contains("kurokeep_request_duration_ms_count{")
            && metrics_text.contains("kurokeep_stored_threads 0"),
        "{metrics_text}"
    );

    // 3. Requests CSV export enforces CSRF, validates bounds, sets security headers, truncates
    //    honestly, and records an audit event.
    let (no_csrf_s, _, no_csrf_body) = admin_raw(
        &h,
        Method::POST,
        "/api/v1/admin/requests/export",
        false,
        Some(json!({})),
    )
    .await;
    assert_eq!(no_csrf_s, StatusCode::FORBIDDEN, "{no_csrf_body}");

    let (bad_s, _, _) = admin_raw(
        &h,
        Method::POST,
        "/api/v1/admin/requests/export",
        true,
        Some(json!({ "limit": 99999 })),
    )
    .await;
    assert_eq!(bad_s, StatusCode::UNPROCESSABLE_ENTITY);

    let (rs, rh, rcsv) = admin_raw(
        &h,
        Method::POST,
        "/api/v1/admin/requests/export",
        true,
        Some(json!({ "app": h.app_id, "days": 7, "limit": 1 })),
    )
    .await;
    assert_eq!(rs, StatusCode::OK, "{rcsv}");
    assert_eq!(
        rh.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()),
        Some("text/csv; charset=utf-8")
    );
    assert_eq!(
        rh.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        rh.get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        rh.get("x-kurokeep-truncated").and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let rlines: Vec<&str> = rcsv.lines().collect();
    assert_eq!(rlines.len(), 2, "header + 1 capped row: {rcsv}");
    assert!(rlines[0].starts_with("id,started_at,app_id,"));
    assert!(rlines[1].contains(&h.model_id));

    // Verify full non-truncated export has header + 2 rows.
    let (rs2, rh2, rcsv2) = admin_raw(
        &h,
        Method::POST,
        "/api/v1/admin/requests/export",
        true,
        Some(json!({ "app": h.app_id, "days": 7, "limit": 100 })),
    )
    .await;
    assert_eq!(rs2, StatusCode::OK);
    assert_eq!(
        rh2.get("x-kurokeep-truncated").and_then(|v| v.to_str().ok()),
        Some("false")
    );
    assert_eq!(rcsv2.lines().count(), 3, "{rcsv2}");

    // 4. Audit CSV export neutralizes ASCII & full-width spreadsheet formula injection, bounds
    //    oversized detail payloads, records filter scope, and audits itself after the snapshot.
    sqlx::query(
        "INSERT INTO audit_events (actor_principal, action, target_kind, target_id, outcome, detail)
         VALUES ($1, 'formula.test', 'test', '=CMD|calc!A0', 'success', '{\"note\":\"+1+1\"}'::jsonb),
                ($1, 'formula.fullwidth', 'test', '　＝CMD|calc!A0', 'success', jsonb_build_object('big', repeat('x', 8192)))",
    )
    .bind(h.user_id)
    .execute(&h.db)
    .await
    .expect("insert formula audit rows");

    let (bad_audit_s, _, _) = admin_raw(
        &h,
        Method::POST,
        "/api/v1/admin/audit/export",
        true,
        Some(json!({ "target_id": "abc" })),
    )
    .await;
    assert_eq!(bad_audit_s, StatusCode::UNPROCESSABLE_ENTITY);

    let (as1, ah1, acsv) = admin_raw(
        &h,
        Method::POST,
        "/api/v1/admin/audit/export",
        true,
        Some(json!({ "days": 7, "limit": 500 })),
    )
    .await;
    assert_eq!(as1, StatusCode::OK, "{acsv}");
    assert_eq!(
        ah1.get("x-kurokeep-truncated").and_then(|v| v.to_str().ok()),
        Some("false")
    );
    assert!(
        acsv.starts_with("id,at,actor_principal,action,target_kind,target_id,outcome,request_id,detail\r\n")
    );
    assert!(
        acsv.contains("\"'=CMD|calc!A0\""),
        "ASCII formula target_id must be neutralized with leading single quote: {acsv}"
    );
    assert!(
        acsv.contains("\"'　＝CMD|calc!A0\""),
        "full-width formula target_id must be neutralized with leading single quote: {acsv}"
    );
    assert!(
        acsv.contains("...[truncated]"),
        "oversized detail JSON must be bounded before export: {acsv}"
    );
    assert!(
        acsv.contains("requests.export"),
        "prior requests.export audit event must appear: {acsv}"
    );
    assert!(
        !acsv.contains("audit.export"),
        "export should record its own audit.export event after taking the snapshot: {acsv}"
    );

    // Confirm audit.export and requests.export recorded explicit scope/filter receipts.
    let (aud_s, aud_v) = h
        .admin(
            Method::GET,
            "/api/v1/admin/audit?action=audit.export&limit=10",
            Value::Null,
        )
        .await;
    assert_eq!(aud_s, StatusCode::OK);
    let _ = json_of;
    let aud_items = aud_v["items"].as_array().expect("audit items");
    assert_eq!(aud_items.len(), 1, "{aud_v}");
    assert_eq!(aud_items[0]["detail"]["scope"], "all", "{aud_v}");
    assert!(aud_items[0]["detail"]["filters"].is_object(), "{aud_v}");
    assert!(
        aud_items[0]["detail"]["bytes"].as_u64().unwrap_or(0) > 0,
        "{aud_v}"
    );

    let (req_aud_s, req_aud_v) = h
        .admin(
            Method::GET,
            "/api/v1/admin/audit?action=requests.export&limit=10",
            Value::Null,
        )
        .await;
    assert_eq!(req_aud_s, StatusCode::OK);
    let req_aud_items = req_aud_v["items"]
        .as_array()
        .expect("requests.export audit items");
    assert_eq!(req_aud_items.len(), 2, "{req_aud_v}");
    assert_eq!(req_aud_items[0]["target_kind"], "app", "{req_aud_v}");
    assert_eq!(req_aud_items[0]["target_id"], h.app_id, "{req_aud_v}");
    assert_eq!(req_aud_items[0]["detail"]["scope"], "app", "{req_aud_v}");

    // 5. Filtered request list + export parity and filter validation.
    let (rq_ok_s, rq_ok_v) = h
        .admin(
            Method::GET,
            &format!(
                "/api/v1/admin/requests?app={}&resource={}&outcome=ok",
                h.app_id, h.model_id
            ),
            Value::Null,
        )
        .await;
    assert_eq!(rq_ok_s, StatusCode::OK, "{rq_ok_v}");
    assert_eq!(rq_ok_v["items"].as_array().expect("items").len(), 2);

    let (rq_none_s, rq_none_v) = h
        .admin(
            Method::GET,
            &format!(
                "/api/v1/admin/requests?resource={}&outcome=upstream_failed",
                h.model_id
            ),
            Value::Null,
        )
        .await;
    assert_eq!(rq_none_s, StatusCode::OK, "{rq_none_v}");
    assert_eq!(rq_none_v["items"].as_array().expect("items").len(), 0);

    let (rq_bad_s, _) = h
        .admin(Method::GET, "/api/v1/admin/requests?outcome=BAD!", Value::Null)
        .await;
    assert_eq!(rq_bad_s, StatusCode::UNPROCESSABLE_ENTITY);

    let (exp_bad_s, _, _) = admin_raw(
        &h,
        Method::POST,
        "/api/v1/admin/requests/export",
        true,
        Some(json!({ "outcome": "BAD!" })),
    )
    .await;
    assert_eq!(exp_bad_s, StatusCode::UNPROCESSABLE_ENTITY);

    let (exp_filt_s, _, exp_filt_csv) = admin_raw(
        &h,
        Method::POST,
        "/api/v1/admin/requests/export",
        true,
        Some(json!({ "resource": h.model_id, "outcome": "ok", "days": 7 })),
    )
    .await;
    assert_eq!(exp_filt_s, StatusCode::OK, "{exp_filt_csv}");
    assert_eq!(exp_filt_csv.lines().count(), 3, "{exp_filt_csv}");

    let (req_aud_s2, req_aud_v2) = h
        .admin(
            Method::GET,
            "/api/v1/admin/audit?action=requests.export&limit=1",
            Value::Null,
        )
        .await;
    assert_eq!(req_aud_s2, StatusCode::OK);
    let latest_export = &req_aud_v2["items"][0];
    assert_eq!(latest_export["detail"]["scope"], "filtered", "{latest_export}");
    assert_eq!(
        latest_export["detail"]["filters"]["resource"], h.model_id,
        "{latest_export}"
    );
    assert_eq!(
        latest_export["detail"]["filters"]["outcome"], "ok",
        "{latest_export}"
    );

    // Prove both resource and outcome predicates exclude non-matching rows in SQL.
    for body in [
        json!({ "resource": "other-model", "outcome": "ok", "days": 7 }),
        json!({ "resource": h.model_id, "outcome": "upstream_failed", "days": 7 }),
    ] {
        let (ns, _, ncsv) = admin_raw(
            &h,
            Method::POST,
            "/api/v1/admin/requests/export",
            true,
            Some(body.clone()),
        )
        .await;
        assert_eq!(ns, StatusCode::OK, "{body}: {ncsv}");
        assert_eq!(ncsv.lines().count(), 1, "expected header only for {body}: {ncsv}");
    }

    let (aud_bad_s, _, _) = admin_raw(
        &h,
        Method::POST,
        "/api/v1/admin/audit/export",
        true,
        Some(json!({ "action": "x".repeat(200) })),
    )
    .await;
    assert_eq!(aud_bad_s, StatusCode::UNPROCESSABLE_ENTITY);

    // Long (>256-char) stored target_id (e.g. refused corpus grant) stays exact-match filterable
    // on both GET /api/v1/admin/audit and POST /api/v1/admin/audit/export.
    let long_target = format!("{}/{}", "r".repeat(140), "c".repeat(140));
    sqlx::query(
        "INSERT INTO audit_events (actor_principal, action, target_kind, target_id, outcome, detail)
         VALUES ($1, 'corpus_grant.create', 'corpus', $2, 'refused', '{}'::jsonb)",
    )
    .bind(h.user_id)
    .bind(&long_target)
    .execute(&h.db)
    .await
    .expect("insert long target_id");
    let (lt_list_s, lt_list_v) = h
        .admin(
            Method::GET,
            &format!("/api/v1/admin/audit?target_kind=corpus&target_id={long_target}"),
            Value::Null,
        )
        .await;
    assert_eq!(lt_list_s, StatusCode::OK, "{lt_list_v}");
    assert_eq!(lt_list_v["items"].as_array().expect("items").len(), 1);
    let (lt_exp_s, _, lt_exp_csv) = admin_raw(
        &h,
        Method::POST,
        "/api/v1/admin/audit/export",
        true,
        Some(json!({ "target_kind": "corpus", "target_id": long_target, "days": 7 })),
    )
    .await;
    assert_eq!(lt_exp_s, StatusCode::OK, "{lt_exp_csv}");
    assert_eq!(lt_exp_csv.lines().count(), 2, "{lt_exp_csv}");
    let (lt_rec_s, lt_rec_v) = h
        .admin(
            Method::GET,
            "/api/v1/admin/audit?action=audit.export&limit=1",
            Value::Null,
        )
        .await;
    assert_eq!(lt_rec_s, StatusCode::OK);
    let rec_target = lt_rec_v["items"][0]["detail"]["filters"]["target_id"]
        .as_str()
        .expect("bounded target_id receipt");
    assert!(
        rec_target.chars().count() <= 256 && rec_target.ends_with("...[truncated]"),
        "receipt target_id must stay within 256 chars including suffix: len={} val={rec_target}",
        rec_target.chars().count()
    );
}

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
