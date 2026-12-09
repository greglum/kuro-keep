use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::{Map, json};

use super::*;

use super::jwks::{JWKS_REFETCH_GAP, JWKS_TTL};

#[path = "oidc_tests/token_claims.rs"]
mod token_claims;

#[allow(clippy::disallowed_methods)]
fn oidc_with_claim(groups_claim: Option<&str>) -> Oidc {
    Oidc {
        http: reqwest::Client::new(),
        issuer: "https://issuer.test".into(),
        client_id: "client".into(),
        client_secret: None,
        scopes: "openid".into(),
        end_session_override: None,
        groups_claim: groups_claim.map(str::to_owned),
        allow_http_endpoints: false,
        cache: Mutex::new(Cache::default()),
    }
}

fn claims_with(extra: Map<String, serde_json::Value>) -> IdClaims {
    IdClaims {
        sub: "alice".into(),
        nonce: None,
        iat: 0,
        azp: None,
        aud: json!("client"),
        email: None,
        name: None,
        extra,
    }
}

fn spawn_jwks_server(response_delay: Duration, max_accepts: usize) -> (Discovery, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test jwks listener");
    let addr = listener.local_addr().expect("listener addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    std::thread::spawn(move || {
        let body = r#"{"keys":[{"kty":"oct","kid":"k1","k":"AQAB"}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        for _ in 0..max_accepts {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                if !response_delay.is_zero() {
                    std::thread::sleep(response_delay);
                }
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        }
    });
    let discovery = Discovery {
        issuer: "https://issuer.test".into(),
        authorization_endpoint: "https://issuer.test/auth".into(),
        token_endpoint: "https://issuer.test/token".into(),
        jwks_uri: format!("http://{addr}/jwks"),
        end_session_endpoint: None,
    };
    (discovery, hits)
}

fn spawn_closing_jwks_server() -> (Discovery, std::sync::mpsc::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind closing jwks listener");
    let addr = listener.local_addr().expect("closing listener addr");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            // Drop without sending HTTP bytes so the client observes a transport error.
            drop(stream);
            let _ = tx.send(());
        }
    });
    let discovery = Discovery {
        issuer: "https://issuer.test".into(),
        authorization_endpoint: "https://issuer.test/auth".into(),
        token_endpoint: "https://issuer.test/token".into(),
        jwks_uri: format!("http://{addr}/jwks"),
        end_session_endpoint: None,
    };
    (discovery, rx)
}

#[test]
fn extract_groups_filters_dedups_and_fails_closed_when_enabled() {
    let mut extra = Map::new();
    extra.insert(
        "groups".into(),
        json!(["eng-team", "eng-team", "BAD UPPER", "../escape", "data-ops", 42]),
    );
    let c = claims_with(extra);

    assert_eq!(oidc_with_claim(None).extract_groups(&c), None);
    assert_eq!(
        oidc_with_claim(Some("groups")).extract_groups(&c),
        Some(vec!["eng-team".into(), "data-ops".into()])
    );
    // Missing claim when sync is enabled returns empty (revokes stale OIDC rows).
    assert_eq!(
        oidc_with_claim(Some("roles")).extract_groups(&c),
        Some(Vec::new())
    );
    // Non-array claim fails closed to empty.
    let mut scalar = Map::new();
    scalar.insert("groups".into(), json!("eng-team"));
    assert_eq!(
        oidc_with_claim(Some("groups")).extract_groups(&claims_with(scalar)),
        Some(Vec::new())
    );
}

#[test]
fn endpoint_validation_requires_https_unless_dev_http_enabled() {
    assert!(validate_endpoint_url("https://idp.example.com/auth", false).is_ok());
    assert!(validate_endpoint_url("http://idp.example.com/auth", false).is_err());
    assert!(validate_endpoint_url("http://localhost:8080/auth", true).is_ok());
    assert!(validate_endpoint_url("javascript:alert(1)", true).is_err());
    assert!(validate_endpoint_url("https://user:pass@idp.example.com/auth", false).is_err());
}

#[tokio::test]
async fn expired_jwks_cache_forces_refetch() {
    let (d, hits) = spawn_jwks_server(Duration::ZERO, 2);
    let mut oidc = oidc_with_claim(None);
    oidc.allow_http_endpoints = true;
    let t0 = Instant::now();

    // First call populates the cache.
    oidc.key_for_at(&d, Some("k1"), t0)
        .await
        .expect("initial jwks fetch");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Fresh cache entry is reused without another HTTP fetch.
    oidc.key_for_at(&d, Some("k1"), t0)
        .await
        .expect("fresh jwks cache hit");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Advancing time beyond JWKS_TTL forces a refetch without subtracting from `Instant::now()`.
    oidc.key_for_at(&d, Some("k1"), t0 + JWKS_TTL + Duration::from_secs(5))
        .await
        .expect("expired jwks cache must refetch");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn concurrent_sign_ins_at_jwks_expiry_share_one_refetch() {
    let (d, hits) = spawn_jwks_server(Duration::from_millis(80), 4);
    let mut oidc = oidc_with_claim(None);
    oidc.allow_http_endpoints = true;
    let t0 = Instant::now();

    oidc.key_for_at(&d, Some("k1"), t0)
        .await
        .expect("initial jwks fetch");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let t_exp = t0 + JWKS_TTL + Duration::from_secs(5);
    let (a, b, c) = tokio::join!(
        oidc.key_for_at(&d, Some("k1"), t_exp),
        oidc.key_for_at(&d, Some("k1"), t_exp),
        oidc.key_for_at(&d, Some("k1"), t_exp),
    );
    assert!(a.is_ok(), "caller A must succeed: {:?}", a.err());
    assert!(b.is_ok(), "caller B must succeed: {:?}", b.err());
    assert!(c.is_ok(), "caller C must succeed: {:?}", c.err());
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "expired concurrent sign-ins must share one JWKS HTTP fetch"
    );
}

fn spawn_scripted_jwks_server(
    response_delay: Duration,
    responses: Vec<(u16, String)>,
) -> (Discovery, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind scripted jwks listener");
    let addr = listener.local_addr().expect("listener addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    std::thread::spawn(move || {
        for (status, body) in responses {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                if !response_delay.is_zero() {
                    std::thread::sleep(response_delay);
                }
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let reason = if status == 200 {
                    "OK"
                } else {
                    "Internal Server Error"
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        }
    });
    let discovery = Discovery {
        issuer: "https://issuer.test".into(),
        authorization_endpoint: "https://issuer.test/auth".into(),
        token_endpoint: "https://issuer.test/token".into(),
        jwks_uri: format!("http://{addr}/jwks"),
        end_session_endpoint: None,
    };
    (discovery, hits)
}

#[tokio::test]
async fn jwks_upstream_failures_propagate_and_do_not_lock_out_callers() {
    let ok_body = r#"{"keys":[{"kty":"oct","kid":"k1","k":"AQAB"}]}"#.to_owned();
    let (d, hits) = spawn_scripted_jwks_server(
        Duration::from_millis(60),
        vec![(500, "boom".into()), (200, ok_body)],
    );
    let mut oidc = oidc_with_claim(None);
    oidc.allow_http_endpoints = true;
    let t0 = Instant::now();

    // Coalesced callers on a failing HTTP 500 JWKS fetch all receive UpstreamFailed (502).
    let (a, b, c) = tokio::join!(
        oidc.key_for_at(&d, Some("k1"), t0),
        oidc.key_for_at(&d, Some("k1"), t0),
        oidc.key_for_at(&d, Some("k1"), t0),
    );
    for res in [a, b, c] {
        let err = res.expect_err("500 jwks must fail");
        assert_eq!(err.code, Code::UpstreamFailed);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // A caller 1s later (inside JWKS_REFETCH_GAP) is not locked out with 401 and recovers.
    oidc.key_for_at(&d, Some("k1"), t0 + Duration::from_secs(1))
        .await
        .expect("recovered jwks fetch must succeed without 30s lockout");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn jwks_network_error_propagates_without_30s_lockout() {
    let (d_dead, dead_hit) = spawn_closing_jwks_server();
    let (d_live, hits) = spawn_jwks_server(Duration::ZERO, 1);
    let mut oidc = oidc_with_claim(None);
    oidc.allow_http_endpoints = true;
    let t0 = Instant::now();

    let err = oidc
        .key_for_at(&d_dead, Some("k1"), t0)
        .await
        .expect_err("network error must fail");
    assert_eq!(err.code, Code::UpstreamFailed);
    dead_hit
        .recv_timeout(Duration::from_secs(2))
        .expect("closing jwks server must observe the failed request");

    oidc.key_for_at(&d_live, Some("k1"), t0 + Duration::from_secs(1))
        .await
        .expect("subsequent fetch within 30s must not be blocked");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unknown_kid_throttles_after_success_but_retries_after_upstream_error() {
    let k1_only = r#"{"keys":[{"kty":"oct","kid":"k1","k":"AQAB"}]}"#.to_owned();
    let k1_and_k2 =
        r#"{"keys":[{"kty":"oct","kid":"k1","k":"AQAB"},{"kty":"oct","kid":"k2","k":"AQAB"}]}"#.to_owned();
    let (d, hits) = spawn_scripted_jwks_server(
        Duration::ZERO,
        vec![
            (200, k1_only.clone()),
            (200, k1_only),
            (500, "upstream down".into()),
            (200, k1_and_k2),
        ],
    );
    let mut oidc = oidc_with_claim(None);
    oidc.allow_http_endpoints = true;
    let t0 = Instant::now();

    // Populate cache at t0 with k1.
    oidc.key_for_at(&d, Some("k1"), t0).await.expect("initial fetch");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Unknown kid within 30s is throttled without hitting upstream.
    let err = oidc
        .key_for_at(&d, Some("bogus"), t0 + Duration::from_secs(5))
        .await
        .expect_err("bogus kid throttled");
    assert_eq!(err.code, Code::Unauthenticated);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Unknown kid after 30s triggers a refetch; still absent -> 401, resets 30s throttle.
    let err = oidc
        .key_for_at(&d, Some("bogus"), t0 + JWKS_REFETCH_GAP + Duration::from_secs(5))
        .await
        .expect_err("bogus kid after refetch");
    assert_eq!(err.code, Code::Unauthenticated);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // Another unknown kid 1s later is throttled again.
    let err = oidc
        .key_for_at(
            &d,
            Some("bogus-2"),
            t0 + JWKS_REFETCH_GAP + Duration::from_secs(6),
        )
        .await
        .expect_err("bogus-2 kid throttled");
    assert_eq!(err.code, Code::Unauthenticated);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // After another 30s gap, a 10s slow failed refetch records completion time (`t_done`):
    // k1 stays usable, `t_fail + 31s` stays throttled (only 21s after completion), and
    // `t_done + 31s` retries upstream and succeeds.
    let t_fail = t0 + JWKS_REFETCH_GAP * 2 + Duration::from_secs(10);
    let t_done = t_fail + Duration::from_secs(10);
    let tick = AtomicUsize::new(0);
    let err = oidc
        .key_for_with_clock(&d, Some("k2"), || {
            if tick.fetch_add(1, Ordering::SeqCst) == 0 {
                t_fail
            } else {
                t_done
            }
        })
        .await
        .expect_err("failed rotation fetch");
    assert_eq!(err.code, Code::UpstreamFailed);
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    oidc.key_for_at(&d, Some("k1"), t_done + Duration::from_secs(1))
        .await
        .expect("existing valid cache entry k1 remains usable");
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    let err_cached = oidc
        .key_for_at(&d, Some("k2"), t_fail + JWKS_REFETCH_GAP + Duration::from_secs(1))
        .await
        .expect_err("cooldown runs from completion time, not fetch start");
    assert_eq!(err_cached.code, Code::UpstreamFailed);
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    oidc.key_for_at(&d, Some("k2"), t_done + JWKS_REFETCH_GAP + Duration::from_secs(1))
        .await
        .expect("rotated k2 succeeds 31s after completion once upstream recovers");
    assert_eq!(hits.load(Ordering::SeqCst), 4);
}
