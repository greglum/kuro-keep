use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use aws_lc_rs::{
    encoding::AsDer,
    rsa::{KeyPair, KeySize, PublicKeyComponents},
    signature::KeyPair as _,
};
use base64::Engine;
use serde_json::{Map, Value, json};

use super::*;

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

fn der_element(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = b.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 {
            return None;
        }
        let len = rest
            .get(..n)?
            .iter()
            .fold(0usize, |a, &x| (a << 8) | usize::from(x));
        (len, rest.get(n..)?)
    };
    Some((tag, rest.get(..len)?, rest.get(len..)?))
}

fn test_rsa_key() -> &'static KeyPair {
    static TEST_KEY: OnceLock<KeyPair> = OnceLock::new();
    TEST_KEY.get_or_init(|| KeyPair::generate(KeySize::Rsa2048).expect("generate test rsa key"))
}

fn rsa_signing_pair(kid: &str) -> (jsonwebtoken::EncodingKey, Value) {
    let key = test_rsa_key();
    let pkcs8 = key.as_der().expect("pkcs8");
    let (0x30, info, _) = der_element(pkcs8.as_ref()).expect("outer seq") else {
        panic!("outer seq");
    };
    let (0x02, _, rest) = der_element(info).expect("ver") else {
        panic!("ver");
    };
    let (0x30, _, rest) = der_element(rest).expect("alg") else {
        panic!("alg");
    };
    let (0x04, pkcs1, _) = der_element(rest).expect("pkcs1") else {
        panic!("pkcs1");
    };
    let public = PublicKeyComponents::<Vec<u8>>::from(key.public_key());
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let jwk = json!({
        "kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid,
        "n": b64(&public.n), "e": b64(&public.e),
    });
    (jsonwebtoken::EncodingKey::from_rsa_der(pkcs1), jwk)
}

fn sign_test_token(enc: &jsonwebtoken::EncodingKey, kid: &str, aud: Value, azp: Option<&str>) -> String {
    sign_test_token_azp(enc, kid, aud, azp.map(|v| json!(v)))
}

fn sign_test_token_azp(enc: &jsonwebtoken::EncodingKey, kid: &str, aud: Value, azp: Option<Value>) -> String {
    let now = jsonwebtoken::get_current_timestamp();
    let mut claims = json!({
        "iss": "https://issuer.test",
        "sub": "alice",
        "aud": aud,
        "iat": now,
        "exp": now + 300,
        "nonce": "nonce-1",
    });
    if let Some(azp) = azp {
        claims["azp"] = azp;
    }
    let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_owned());
    jsonwebtoken::encode(&header, &claims, enc).expect("sign id token")
}

#[tokio::test]
async fn azp_must_match_client_id_when_present_even_for_single_aud() {
    let (enc, jwk) = rsa_signing_pair("k1");
    let jwks: JwkSet = serde_json::from_value(json!({ "keys": [jwk] })).expect("jwkset");
    let oidc = oidc_with_claim(None);
    oidc.cache.lock().unwrap_or_else(|e| e.into_inner()).jwks = Some((jwks, Instant::now()));
    let d = Discovery {
        issuer: "https://issuer.test".into(),
        authorization_endpoint: "https://issuer.test/auth".into(),
        token_endpoint: "https://issuer.test/token".into(),
        jwks_uri: "https://issuer.test/jwks".into(),
        end_session_endpoint: None,
    };

    // Single aud without azp or matching client_id succeeds.
    let ok_none = sign_test_token(&enc, "k1", json!("client"), None);
    assert!(oidc.validate(&d, &ok_none, "nonce-1").await.is_ok());
    let ok_match = sign_test_token(&enc, "k1", json!("client"), Some("client"));
    assert!(oidc.validate(&d, &ok_match, "nonce-1").await.is_ok());
    let ok_single_arr = sign_test_token(&enc, "k1", json!(["client"]), None);
    assert!(oidc.validate(&d, &ok_single_arr, "nonce-1").await.is_ok());

    // Single aud (string or 1-element array) with wrong or explicit null azp is rejected.
    let bad_null = sign_test_token_azp(&enc, "k1", json!("client"), Some(Value::Null));
    let err = oidc
        .validate(&d, &bad_null, "nonce-1")
        .await
        .expect_err("explicit null azp must fail");
    assert_eq!(err.code, Code::Unauthenticated);

    let bad_single = sign_test_token(&enc, "k1", json!("client"), Some("other-client"));
    let err = oidc
        .validate(&d, &bad_single, "nonce-1")
        .await
        .expect_err("single aud wrong azp must fail");
    assert_eq!(err.code, Code::Unauthenticated);

    let bad_single_arr = sign_test_token(&enc, "k1", json!(["client"]), Some("other-client"));
    let err = oidc
        .validate(&d, &bad_single_arr, "nonce-1")
        .await
        .expect_err("single-element aud array wrong azp must fail");
    assert_eq!(err.code, Code::Unauthenticated);

    // Additional untrusted audience must be rejected even with matching azp; repeated client_id requires azp == client_id.
    let untrusted_aud = sign_test_token(&enc, "k1", json!(["client", "other"]), Some("client"));
    assert_eq!(
        oidc.validate(&d, &untrusted_aud, "nonce-1")
            .await
            .expect_err("untrusted additional audience must fail")
            .code,
        Code::Unauthenticated
    );
    let multi_missing = sign_test_token(&enc, "k1", json!(["client", "client"]), None);
    assert_eq!(
        oidc.validate(&d, &multi_missing, "nonce-1")
            .await
            .expect_err("multi aud without azp must fail")
            .code,
        Code::Unauthenticated
    );
    let multi_wrong = sign_test_token(&enc, "k1", json!(["client", "client"]), Some("other"));
    assert_eq!(
        oidc.validate(&d, &multi_wrong, "nonce-1")
            .await
            .expect_err("multi aud wrong azp must fail")
            .code,
        Code::Unauthenticated
    );
    let multi_ok = sign_test_token(&enc, "k1", json!(["client", "client"]), Some("client"));
    assert!(oidc.validate(&d, &multi_ok, "nonce-1").await.is_ok());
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
    let closed_listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let dead_addr = closed_listener.local_addr().expect("dead addr");
    drop(closed_listener);

    let d_dead = Discovery {
        issuer: "https://issuer.test".into(),
        authorization_endpoint: "https://issuer.test/auth".into(),
        token_endpoint: "https://issuer.test/token".into(),
        jwks_uri: format!("http://{dead_addr}/jwks"),
        end_session_endpoint: None,
    };
    let (d_live, hits) = spawn_jwks_server(Duration::ZERO, 1);
    let mut oidc = oidc_with_claim(None);
    oidc.allow_http_endpoints = true;
    let t0 = Instant::now();

    let err = oidc
        .key_for_at(&d_dead, Some("k1"), t0)
        .await
        .expect_err("network error must fail");
    assert_eq!(err.code, Code::UpstreamFailed);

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
