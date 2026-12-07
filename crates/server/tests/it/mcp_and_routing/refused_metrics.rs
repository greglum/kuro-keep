use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::gp_support::{self, CSRF};

#[tokio::test]
async fn refusals_share_unknown_resource_across_ledger_export_and_metrics() {
    let h = gp_support::setup().await;
    let (status, body) = h
        .admin(
            Method::POST,
            "/api/v1/admin/routes",
            json!({
                "id": "known-route",
                "display_name": "Known route",
                "app_id": h.app_id,
                "strategy": "failover",
                "targets": [{ "resource_id": h.model_id }],
                "enabled": false
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = h
        .admin(
            Method::POST,
            "/api/v1/admin/mcp-upstreams",
            json!({
                "id": "known-upstream",
                "display_name": "Known upstream",
                "endpoint_url": "https://upstream.test/mcp"
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let oversized = "x".repeat(200);
    let unknown = [
        "ghost-001",
        "ghost-002",
        "mcp:ghost-up",
        "..%2Fbad!segment",
        &oversized,
    ];
    let known = [h.model_id.as_str(), "known-route", "mcp:known-upstream"];
    for target in unknown.into_iter().chain(known) {
        let (status, body) = h
            .app_api(Method::POST, &format!("/_mw/api/v1/sql/{target}/read"), json!({}))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{target}: {body}");
        assert_eq!(body["error"]["code"], "forbidden");
    }

    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT resource_id, outcome, COUNT(*) FROM resource_requests
          WHERE app_id = $1 GROUP BY resource_id, outcome",
    )
    .bind(&h.app_id)
    .fetch_all(&h.db)
    .await
    .expect("recorded refusals");
    let expected = [("_unknown", 5), (known[0], 1), (known[1], 1), (known[2], 1)];
    assert_eq!(rows.len(), expected.len(), "{rows:?}");
    for (resource, count) in expected {
        assert!(
            rows.contains(&(resource.to_owned(), "forbidden".to_owned(), count)),
            "{rows:?}"
        );
    }

    let (status, body) = h
        .admin(
            Method::GET,
            "/api/v1/admin/requests?resource=_unknown",
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"].as_array().expect("request list");
    assert_eq!(items.len(), unknown.len());
    assert!(items.iter().all(|item| item["resource_id"] == "_unknown"));

    let origin = format!("http://{}", h.mgmt_host);
    let (status, csv) = h
        .send(h.req(
            Method::POST,
            &h.mgmt_host,
            "/api/v1/admin/requests/export",
            &[
                ("cookie", &h.op_cookie),
                ("x-csrf-token", CSRF),
                ("origin", &origin),
            ],
            Some(json!({ "resource": "_unknown" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&csv));
    let csv = String::from_utf8(csv).expect("CSV");
    let rows: Vec<_> = csv.lines().skip(1).collect();
    assert_eq!(rows.len(), unknown.len(), "{csv}");
    assert!(rows.iter().all(|row| row.contains(",_unknown,")), "{csv}");

    let (status, metrics) = h
        .send(h.req(
            Method::GET,
            &h.mgmt_host,
            "/api/v1/admin/metrics",
            &[("cookie", &h.op_cookie)],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&metrics));
    let metrics = String::from_utf8(metrics).expect("Prometheus text");
    for family in ["kurokeep_requests_total", "kurokeep_retained_requests"] {
        let samples: Vec<_> = metrics.lines().filter(|line| line.starts_with(family)).collect();
        assert_eq!(samples.len(), expected.len(), "{samples:?}");
        for (resource, count) in expected {
            let sample = format!(
                "{family}{{app_id=\"{}\",resource_id=\"{resource}\",operation=\"sql.query\",outcome=\"forbidden\"}} {count}",
                h.app_id
            );
            assert!(samples.contains(&sample.as_str()), "{samples:?}");
        }
    }
}
