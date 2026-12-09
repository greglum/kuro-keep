use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::{
    extract::ConnectInfo,
    http::{HeaderMap, Method, StatusCode, header},
};
use kernel::api_key::{HEADER_RATELIMIT_LIMIT, HEADER_REQUEST_ID};
use serde_json::json;
use sqlx::types::Uuid;

use super::{harness::Harness, harness::setup, parse_json};

async fn call_models_with_headers(
    h: &Harness,
    peer: IpAddr,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = h.build_req(Method::GET, &h.app_a_host, "/v1/models", headers, None);
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(peer, 40000)));
    h.send(req).await
}

async fn call_models_from(h: &Harness, peer: IpAddr, token: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let auth = format!("Bearer {token}");
    call_models_with_headers(h, peer, &[("authorization", auth.as_str())]).await
}

async fn has_last_used(h: &Harness, key_id: Uuid) -> bool {
    sqlx::query_scalar("SELECT last_used_at IS NOT NULL FROM api_keys WHERE id = $1")
        .bind(key_id)
        .fetch_one(&h.db)
        .await
        .expect("query api_keys.last_used_at")
}

#[tokio::test]
async fn api_key_auth_limits_failures_per_ip_and_fails_closed_on_invalid_scopes() {
    let h = setup().await;
    let (_, valid_tok) = h.create_key("valid-burst", json!({})).await;
    let (_, rpm_tok) = h.create_key("rpm-one", json!({ "rpm_limit": 1 })).await;
    let (clean_id, clean_tok) = h.create_key("clean-unused", json!({})).await;
    let clean_uuid: Uuid = clean_id.parse().expect("clean uuid");
    let (scope_id, scope_tok) = h.create_key("scope-check", json!({ "rpm_limit": 1 })).await;
    let scope_uuid: Uuid = scope_id.parse().expect("scope uuid");
    let scope_prefix = scope_tok.split('.').next().expect("prefix");

    // 1. Valid burst of 35 requests from one IP never debits auth_failures.
    let peer_good = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10));
    for i in 0..35 {
        let (st, _, _) = call_models_from(&h, peer_good, &valid_tok).await;
        assert_eq!(st, StatusCode::OK, "valid burst iter {i}");
    }

    // 2. Authenticated per-key RPM 429s do not debit the per-IP auth failure bucket.
    let peer_rpm = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 11));
    let (st, _, _) = call_models_from(&h, peer_rpm, &rpm_tok).await;
    assert_eq!(st, StatusCode::OK);
    for i in 0..34 {
        let (st, hdrs, _) = call_models_from(&h, peer_rpm, &rpm_tok).await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "rpm iter {i}");
        assert_eq!(
            hdrs.get(HEADER_RATELIMIT_LIMIT).and_then(|v| v.to_str().ok()),
            Some("1")
        );
    }
    let (st, _, _) = call_models_from(&h, peer_rpm, &valid_tok).await;
    assert_eq!(st, StatusCode::OK, "per-key RPM 429 must not block peer IP");

    // 3. Unauthenticated flood exhausts burst (30) and short-circuits valid keys on that IP
    //    without touching last_used_at or impacting other peers.
    let peer_flood = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 20));
    let bogus_tok = "kkp_unknown01.secret_token_1234567890";
    for i in 0..30 {
        let (st, _, body) = call_models_from(&h, peer_flood, bogus_tok).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "flood iter {i}");
        assert_eq!(parse_json(&body)["error"]["code"], "invalid_api_key");
    }
    let (st, hdrs, body) = call_models_from(&h, peer_flood, bogus_tok).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(parse_json(&body)["error"]["code"], "rate_limit_exceeded");
    let retry_after: u64 = hdrs
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .expect("numeric Retry-After");
    assert!(retry_after >= 1);
    assert!(
        hdrs.get(HEADER_REQUEST_ID)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.is_empty())
    );

    assert!(!has_last_used(&h, clean_uuid).await);
    let (st, _, body) = call_models_from(&h, peer_flood, &clean_tok).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(parse_json(&body)["error"]["code"], "rate_limit_exceeded");
    assert!(
        !has_last_used(&h, clean_uuid).await,
        "short-circuited 429 must not update last_used_at"
    );
    let (st, _, _) = call_models_from(&h, peer_good, &valid_tok).await;
    assert_eq!(st, StatusCode::OK, "unrelated peer must stay unaffected");

    // 4. IPv6 /64 siblings share one failure bucket.
    let v6_a = IpAddr::V6("2001:db8:44:1::1".parse::<Ipv6Addr>().expect("v6_a"));
    let v6_b = IpAddr::V6("2001:db8:44:1:ffff::2".parse::<Ipv6Addr>().expect("v6_b"));
    for i in 0..30 {
        let (st, _, _) = call_models_from(&h, v6_a, bogus_tok).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "v6 iter {i}");
    }
    let (st, hdrs, body) = call_models_from(&h, v6_b, bogus_tok).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(parse_json(&body)["error"]["code"], "rate_limit_exceeded");
    assert!(hdrs.contains_key(header::RETRY_AFTER));

    // 5. Fail-closed scopes run before per-key RPM consumption and last_used_at updates.
    let peer_scope = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 30));
    assert!(!has_last_used(&h, scope_uuid).await);

    sqlx::query("UPDATE api_keys SET scopes = ARRAY['model.generate', 'bogus.scope']::text[] WHERE id = $1")
        .bind(scope_uuid)
        .execute(&h.db)
        .await
        .expect("set unknown scope");
    let (st, _, body) = call_models_from(&h, peer_scope, &scope_tok).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(parse_json(&body)["error"]["code"], "invalid_api_key");
    assert!(!has_last_used(&h, scope_uuid).await);
    let invalid_audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events
          WHERE action = 'api_key.auth'
            AND outcome = 'refused'
            AND target_id = $1
            AND detail->>'reason' = 'invalid_scope'",
    )
    .bind(scope_prefix)
    .fetch_one(&h.db)
    .await
    .expect("count invalid_scope audits");
    assert_eq!(invalid_audits, 1);

    sqlx::query("UPDATE api_keys SET scopes = ARRAY[]::text[] WHERE id = $1")
        .bind(scope_uuid)
        .execute(&h.db)
        .await
        .expect("set empty scopes");
    let (st, _, body) = call_models_from(&h, peer_scope, &scope_tok).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(parse_json(&body)["error"]["code"], "invalid_api_key");
    assert!(!has_last_used(&h, scope_uuid).await);

    sqlx::query("UPDATE api_keys SET scopes = ARRAY['model.generate', 'model.decide']::text[] WHERE id = $1")
        .bind(scope_uuid)
        .execute(&h.db)
        .await
        .expect("set disallowed api-key scope");
    let (st, _, body) = call_models_from(&h, peer_scope, &scope_tok).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(parse_json(&body)["error"]["code"], "invalid_api_key");
    assert!(!has_last_used(&h, scope_uuid).await);
    let invalid_audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events
          WHERE action = 'api_key.auth'
            AND outcome = 'refused'
            AND target_id = $1
            AND detail->>'reason' = 'invalid_scope'",
    )
    .bind(scope_prefix)
    .fetch_one(&h.db)
    .await
    .expect("count invalid_scope audits after disallowed scope");
    assert_eq!(invalid_audits, 3);

    sqlx::query("UPDATE api_keys SET scopes = ARRAY['model.generate']::text[] WHERE id = $1")
        .bind(scope_uuid)
        .execute(&h.db)
        .await
        .expect("restore scopes");
    let (st, _, _) = call_models_from(&h, peer_scope, &scope_tok).await;
    assert_eq!(
        st,
        StatusCode::OK,
        "rejected invalid_scope calls must not consume the 1 RPM slot"
    );
    assert!(has_last_used(&h, scope_uuid).await);

    // 6. Missing credential headers return 401 without debiting the per-IP failure bucket,
    //    while present malformed credentials still reach 429 after 30 failures.
    let peer_missing = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 40));
    for i in 0..40 {
        let (st, _, body) = call_models_with_headers(&h, peer_missing, &[]).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "missing creds iter {i}");
        assert_eq!(parse_json(&body)["error"]["code"], "invalid_api_key");
    }
    let (st, _, _) = call_models_from(&h, peer_missing, &valid_tok).await;
    assert_eq!(st, StatusCode::OK, "valid key succeeds after missing-cred flood");

    let peer_malformed = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 41));
    for i in 0..30 {
        let (st, _, body) = call_models_with_headers(&h, peer_malformed, &[("x-api-key", "bogus")]).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "malformed iter {i}");
        assert_eq!(parse_json(&body)["error"]["code"], "invalid_api_key");
    }
    let (st, _, body) = call_models_with_headers(&h, peer_malformed, &[("x-api-key", "bogus")]).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(parse_json(&body)["error"]["code"], "rate_limit_exceeded");
}
