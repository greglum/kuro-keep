use std::sync::OnceLock;

use aws_lc_rs::{
    encoding::AsDer,
    rsa::{KeyPair, KeySize, PublicKeyComponents},
    signature::KeyPair as _,
};
use base64::Engine;
use serde_json::{Value, json};

use super::{Algorithm, Code, Discovery, Instant, JwkSet, Oidc, oidc_with_claim};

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

fn base_claims(now: u64) -> Value {
    json!({
        "iss": "https://issuer.test",
        "sub": "alice",
        "aud": "client",
        "iat": now,
        "exp": now + 300,
        "nonce": "nonce-1",
    })
}

fn sign_test_token(enc: &jsonwebtoken::EncodingKey, kid: &str, aud: Value, azp: Option<&str>) -> String {
    sign_test_token_azp(enc, kid, aud, azp.map(|v| json!(v)))
}

fn sign_test_token_azp(enc: &jsonwebtoken::EncodingKey, kid: &str, aud: Value, azp: Option<Value>) -> String {
    let mut claims = base_claims(jsonwebtoken::get_current_timestamp());
    claims["aud"] = aud;
    if let Some(azp) = azp {
        claims["azp"] = azp;
    }
    let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_owned());
    jsonwebtoken::encode(&header, &claims, enc).expect("sign id token")
}

fn test_oidc_and_discovery(jwk: Value) -> (Oidc, Discovery) {
    let jwks: JwkSet = serde_json::from_value(json!({ "keys": [jwk] })).expect("jwkset");
    let oidc = oidc_with_claim(None);
    oidc.cache.lock().unwrap_or_else(|e| e.into_inner()).jwks = Some((jwks, Instant::now()));
    let discovery = Discovery {
        issuer: "https://issuer.test".into(),
        authorization_endpoint: "https://issuer.test/auth".into(),
        token_endpoint: "https://issuer.test/token".into(),
        jwks_uri: "https://issuer.test/jwks".into(),
        end_session_endpoint: None,
    };
    (oidc, discovery)
}

#[tokio::test]
async fn azp_must_match_client_id_when_present_even_for_single_aud() {
    let (enc, jwk) = rsa_signing_pair("k1");
    let (oidc, d) = test_oidc_and_discovery(jwk);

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
async fn id_token_rejects_bad_issuer_expiry_signature_algorithm_and_crit() {
    enum Case {
        ValidRs256,
        WrongIss,
        ExpiredPastLeeway,
        AlgHs256Confusion,
        TamperedPayload,
        UnknownCrit,
    }

    let (enc, jwk) = rsa_signing_pair("k1");
    let (oidc, d) = test_oidc_and_discovery(jwk);
    let now = jsonwebtoken::get_current_timestamp();
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);

    let cases = [
        ("valid_rs256_control", Case::ValidRs256, true),
        ("wrong_iss", Case::WrongIss, false),
        ("expired_past_leeway", Case::ExpiredPastLeeway, false),
        ("alg_hs256_confusion", Case::AlgHs256Confusion, false),
        ("tampered_payload", Case::TamperedPayload, false),
        ("unknown_crit_header", Case::UnknownCrit, false),
    ];

    for (name, case, expect_ok) in cases {
        let mut claims = base_claims(now);
        let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
        header.kid = Some("k1".to_owned());

        let token = match case {
            Case::ValidRs256 => jsonwebtoken::encode(&header, &claims, &enc).expect("sign control"),
            Case::WrongIss => {
                claims["iss"] = json!("https://evil.test");
                jsonwebtoken::encode(&header, &claims, &enc).expect("sign wrong iss")
            }
            Case::ExpiredPastLeeway => {
                claims["exp"] = json!(now.saturating_sub(65));
                jsonwebtoken::encode(&header, &claims, &enc).expect("sign expired")
            }
            Case::AlgHs256Confusion => {
                let hmac_key = jsonwebtoken::EncodingKey::from_secret(test_rsa_key().public_key().as_ref())
                    .expect("hmac key from rsa pub");
                header.alg = Algorithm::HS256;
                jsonwebtoken::encode(&header, &claims, &hmac_key).expect("sign hs256 confusion")
            }
            Case::TamperedPayload => {
                let signed = jsonwebtoken::encode(&header, &claims, &enc).expect("sign before tampering");
                let parts: Vec<&str> = signed.split('.').collect();
                claims["sub"] = json!("mallory");
                let payload = serde_json::to_vec(&claims).expect("serialize claims");
                format!("{}.{}.{}", parts[0], b64(&payload), parts[2])
            }
            Case::UnknownCrit => {
                header.crit = Some(vec!["x-unknown-ext".to_owned()]);
                jsonwebtoken::encode(&header, &claims, &enc).expect("sign unknown crit")
            }
        };

        let res = oidc.validate(&d, &token, "nonce-1").await;
        if expect_ok {
            assert!(res.is_ok(), "{name} positive control must pass: {:?}", res.err());
        } else {
            let err = res.expect_err(&format!("{name} must fail"));
            assert_eq!(err.code, Code::Unauthenticated, "{name} error code");
        }
    }
}
