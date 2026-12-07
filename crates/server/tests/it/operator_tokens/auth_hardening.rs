use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, StatusCode},
};
use kernel::context::OperatorScope;
use serde_json::Value;
use sqlx::types::Uuid;

use super::{Env, env};

async fn call_bearer_from(
    e: &Env,
    peer: IpAddr,
    token: &str,
    method: Method,
    path: &str,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", &e.mgmt_host)
        .header("authorization", format!("Bearer {token}"))
        .extension(ConnectInfo(SocketAddr::new(peer, 40000)))
        .body(Body::empty())
        .expect("req");
    e.send(req).await
}

#[tokio::test]
async fn operator_token_forbidden_does_not_touch_last_used_and_failures_audit_and_limit() {
    let suffix = format!("h{}", &Uuid::new_v4().simple().to_string()[..8]);
    let e = env(&suffix).await;
    let _op = e.principal("op-hard", true).await;

    // 1. Out-of-scope 403 must leave last_used_at NULL; allowed 200 populates it.
    let read_tok = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-hard",
        "scope-check",
        &[OperatorScope::AdminRead],
        8,
    )
    .await
    .expect("mint read_tok");

    let peer_good = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10));
    let (st, _) = call_bearer_from(
        &e,
        peer_good,
        &read_tok.token,
        Method::GET,
        "/api/v1/admin/metrics",
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let has_last_used: bool =
        sqlx::query_scalar("SELECT last_used_at IS NOT NULL FROM operator_tokens WHERE id = $1")
            .bind(read_tok.id)
            .fetch_one(&e.kernel.db)
            .await
            .expect("query last_used_at");
    assert!(!has_last_used, "403 denial must not update last_used_at");

    let (st, _) = call_bearer_from(&e, peer_good, &read_tok.token, Method::GET, "/api/v1/me").await;
    assert_eq!(st, StatusCode::OK);
    let has_last_used: bool =
        sqlx::query_scalar("SELECT last_used_at IS NOT NULL FROM operator_tokens WHERE id = $1")
            .bind(read_tok.id)
            .fetch_one(&e.kernel.db)
            .await
            .expect("query last_used_at after 200");
    assert!(has_last_used, "allowed 200 call must update last_used_at");

    // 2. Valid high-frequency bursts never trigger per-IP failure rate limiting.
    for i in 0..25 {
        let (st, _) = call_bearer_from(&e, peer_good, &read_tok.token, Method::GET, "/api/v1/me").await;
        assert_eq!(st, StatusCode::OK, "valid burst iter {i}");
    }

    // 3. Failure audit reasons (bad_secret, revoked, expired, principal_disabled, not_operator)
    // and per-token failure audit throttling (5 per 60s).
    let audit_tok = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-hard",
        "bad-secret",
        &[OperatorScope::AdminRead],
        8,
    )
    .await
    .expect("mint audit_tok");
    let bad_tok = format!("{}.wrong_secret_value_0123456789", audit_tok.token_prefix);
    let peer_a = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 11));
    let peer_b = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 12));
    for i in 0..7 {
        let peer = if i < 4 { peer_a } else { peer_b };
        let (st, _) = call_bearer_from(&e, peer, &bad_tok, Method::GET, "/api/v1/me").await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    let bad_secret_audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events
          WHERE action = 'operator_token.auth'
            AND outcome = 'refused'
            AND target_id = $1
            AND detail->>'reason' = 'bad_secret'",
    )
    .bind(&audit_tok.token_prefix)
    .fetch_one(&e.kernel.db)
    .await
    .expect("count bad_secret audits");
    assert_eq!(bad_secret_audits, 5, "per-token fail audit must throttle at 5");

    // Revoked token.
    let revoked_tok = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-hard",
        "revoked",
        &[OperatorScope::AdminRead],
        8,
    )
    .await
    .expect("mint revoked_tok");
    sqlx::query("UPDATE operator_tokens SET revoked_at = now() WHERE id = $1")
        .bind(revoked_tok.id)
        .execute(&e.kernel.db)
        .await
        .expect("revoke row");
    let (st, _) = call_bearer_from(&e, peer_a, &revoked_tok.token, Method::GET, "/api/v1/me").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Expired token.
    let expired_tok = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-hard",
        "expired",
        &[OperatorScope::AdminRead],
        8,
    )
    .await
    .expect("mint expired_tok");
    sqlx::query("UPDATE operator_tokens SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(expired_tok.id)
        .execute(&e.kernel.db)
        .await
        .expect("expire row");
    let (st, _) = call_bearer_from(&e, peer_a, &expired_tok.token, Method::GET, "/api/v1/me").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Principal disabled in DB without token revocation.
    let dis_op = e.principal("op-hard-dis", true).await;
    let dis_tok = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-hard-dis",
        "dis",
        &[OperatorScope::AdminRead],
        8,
    )
    .await
    .expect("mint dis_tok");
    sqlx::query("UPDATE principals SET disabled_at = now() WHERE id = $1")
        .bind(dis_op)
        .execute(&e.kernel.db)
        .await
        .expect("disable principal");
    let (st, _) = call_bearer_from(&e, peer_b, &dis_tok.token, Method::GET, "/api/v1/me").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Principal demoted (`not_operator`) in DB without token revocation.
    let dem_op = e.principal("op-hard-dem", true).await;
    let dem_tok = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-hard-dem",
        "dem",
        &[OperatorScope::AdminRead],
        8,
    )
    .await
    .expect("mint dem_tok");
    sqlx::query("UPDATE principals SET is_operator = false WHERE id = $1")
        .bind(dem_op)
        .execute(&e.kernel.db)
        .await
        .expect("demote principal");
    let (st, _) = call_bearer_from(&e, peer_b, &dem_tok.token, Method::GET, "/api/v1/me").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    for (prefix, expected_reason) in [
        (&revoked_tok.token_prefix, "revoked"),
        (&expired_tok.token_prefix, "expired"),
        (&dis_tok.token_prefix, "principal_disabled"),
        (&dem_tok.token_prefix, "not_operator"),
    ] {
        let reason: Option<String> = sqlx::query_scalar(
            "SELECT detail->>'reason' FROM audit_events
              WHERE action = 'operator_token.auth' AND outcome = 'refused' AND target_id = $1
              ORDER BY id DESC LIMIT 1",
        )
        .bind(prefix)
        .fetch_optional(&e.kernel.db)
        .await
        .expect("query failure audit");
        assert_eq!(reason.as_deref(), Some(expected_reason), "prefix {prefix}");
    }

    // 4. More than 10 failed bearer attempts from one IP triggers 503 overloaded without
    // affecting another IP.
    let peer_brute = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 99));
    for i in 0..10 {
        let (st, _) = call_bearer_from(&e, peer_brute, &bad_tok, Method::GET, "/api/v1/me").await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "failure attempt {i}");
    }
    let (st, overload_body) =
        call_bearer_from(&e, peer_brute, &read_tok.token, Method::GET, "/api/v1/me").await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{overload_body}");
    assert_eq!(overload_body["error"]["code"], "overloaded");

    let (st, _) = call_bearer_from(&e, peer_good, &read_tok.token, Method::GET, "/api/v1/me").await;
    assert_eq!(st, StatusCode::OK);
}
