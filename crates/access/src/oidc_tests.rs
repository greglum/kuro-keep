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
