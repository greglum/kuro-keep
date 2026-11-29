use std::sync::OnceLock;

use aws_lc_rs::{
    encoding::AsDer,
    rsa::{KeyPair, KeySize, PublicKeyComponents},
    signature::KeyPair as _,
};
use base64::Engine;
use serde_json::{Value, json};

use super::{Algorithm, Code, Discovery, Instant, JwkSet, oidc_with_claim};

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
