//! Local OIDC issuer for development and tests only. Never configure it in production.
//!
//! It implements discovery, JWKS (an RSA key generated at start), `/authorize` (auto-approves
//! the subject named by `login_hint`, or shows a form of test subjects), `/token` (code exchange
//! with client authentication and PKCE S256; codes are single use and live 60 seconds) and
//! `/end_session`. ID tokens are genuinely RS256-signed, so the middleware validates them the
//! same way it validates a real issuer's.
//!
//! This file is self-contained (no `crate::` paths) so the access crate's tests can include it.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use aws_lc_rs::{
    encoding::AsDer,
    rsa::{KeyPair, KeySize, PublicKeyComponents},
    signature::KeyPair as _,
};
use axum::{
    Form, Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::Engine;
use serde_json::{Value, json};
use sha2::Digest;

const CODE_TTL: Duration = Duration::from_secs(60);
const TOKEN_TTL: u64 = 300;
const KID: &str = "fixture-1";

#[derive(Clone, Debug)]
pub struct IssuerConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub redirects: Vec<String>,
    pub subjects: Vec<String>,
}

struct Grant {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    nonce: Option<String>,
    subject: String,
    groups: Option<Vec<String>>,
    expires: Instant,
}

struct Issuer {
    cfg: IssuerConfig,
    key: jsonwebtoken::EncodingKey,
    jwk: Value,
    codes: Mutex<HashMap<String, Grant>>,
}

type Shared = Arc<Issuer>;

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A fresh 2048-bit RSA signing key.
pub fn generate_key() -> Result<KeyPair, String> {
    KeyPair::generate(KeySize::Rsa2048).map_err(|e| format!("cannot generate key: {e}"))
}

/// One DER element: its tag, its contents and what follows it. Definite lengths only.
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

/// The PKCS#1 `RSAPrivateKey` inside a PKCS#8 `PrivateKeyInfo` (RFC 5208: a SEQUENCE of the
/// version INTEGER, the algorithm SEQUENCE and the key OCTET STRING). jsonwebtoken signs with
/// PKCS#1; aws-lc-rs exports PKCS#8.
fn pkcs1_from_pkcs8(pkcs8: &[u8]) -> Option<&[u8]> {
    let (0x30, info, _) = der_element(pkcs8)? else {
        return None;
    };
    let (0x02, _, rest) = der_element(info)? else {
        return None;
    };
    let (0x30, _, rest) = der_element(rest)? else {
        return None;
    };
    let (0x04, key, _) = der_element(rest)? else {
        return None;
    };
    Some(key)
}

pub fn router(cfg: IssuerConfig, key: &KeyPair) -> Result<Router, String> {
    let pkcs8 = key.as_der().map_err(|e| format!("cannot encode key: {e}"))?;
    let der = pkcs1_from_pkcs8(pkcs8.as_ref()).ok_or("cannot encode key: unexpected PKCS#8 layout")?;
    let public = PublicKeyComponents::<Vec<u8>>::from(key.public_key());
    let jwk = json!({
        "kty": "RSA", "use": "sig", "alg": "RS256", "kid": KID,
        "n": b64(&public.n), "e": b64(&public.e),
    });
    let state = Arc::new(Issuer {
        cfg,
        key: jsonwebtoken::EncodingKey::from_rsa_der(der),
        jwk,
        codes: Mutex::new(HashMap::new()),
    });
    Ok(Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/jwks", get(jwks))
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .route("/end_session", get(end_session))
        .with_state(state))
}

async fn discovery(State(s): State<Shared>) -> Json<Value> {
    let i = s.cfg.issuer.trim_end_matches('/');
    Json(json!({
        "issuer": i,
        "authorization_endpoint": format!("{i}/authorize"),
        "token_endpoint": format!("{i}/token"),
        "jwks_uri": format!("{i}/jwks"),
        "end_session_endpoint": format!("{i}/end_session"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["client_secret_basic"],
        "scopes_supported": ["openid", "email", "profile"],
    }))
}

async fn jwks(State(s): State<Shared>) -> Json<Value> {
    Json(json!({ "keys": [s.jwk] }))
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn bad_request(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Html(format!("<p>{}</p>", escape(message))),
    )
        .into_response()
}

fn with_query(base: &str, pairs: &[(&str, &str)]) -> String {
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}{query}")
}

async fn authorize(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let get = |k: &str| q.get(k).map(String::as_str);
    if get("client_id") != Some(s.cfg.client_id.as_str()) {
        return bad_request("unknown client_id");
    }
    let Some(redirect) = get("redirect_uri").filter(|r| s.cfg.redirects.iter().any(|x| x == r)) else {
        return bad_request("redirect_uri is not registered");
    };
    let state = get("state").unwrap_or_default();
    let fail = |error: &str| {
        Redirect::to(&with_query(redirect, &[("error", error), ("state", state)])).into_response()
    };
    let scopes_ok = get("scope").is_some_and(|sc| sc.split(' ').any(|x| x == "openid"));
    if get("response_type") != Some("code") || !scopes_ok {
        return fail("invalid_request");
    }
    let Some(challenge) = get("code_challenge").filter(|c| (43..=128).contains(&c.len())) else {
        return fail("invalid_request");
    };
    if get("code_challenge_method") != Some("S256") {
        return fail("invalid_request");
    }
    let Some(subject) = get("login_hint") else {
        // A tiny chooser that resubmits the same request with a login_hint.
        let hidden: String = q
            .iter()
            .map(|(k, v)| {
                format!(
                    "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
                    escape(k),
                    escape(v)
                )
            })
            .collect();
        let buttons: String = s
            .cfg
            .subjects
            .iter()
            .map(|sub| {
                format!(
                    "<button name=\"login_hint\" value=\"{0}\">{0}</button>",
                    escape(sub)
                )
            })
            .collect();
        return Html(format!(
            "<!doctype html><title>Fixture sign-in</title><h1>Choose a test user</h1>\
             <form method=\"get\" action=\"/authorize\">{hidden}{buttons}</form>"
        ))
        .into_response();
    };
    if !s.cfg.subjects.iter().any(|x| x == subject) {
        return fail("access_denied");
    }
    let code = b64(&rand::random::<[u8; 32]>());
    let mut codes = s.codes.lock().unwrap_or_else(|p| p.into_inner());
    codes.retain(|_, g| g.expires > Instant::now());
    codes.insert(
        code.clone(),
        Grant {
            client_id: s.cfg.client_id.clone(),
            redirect_uri: redirect.to_owned(),
            challenge: challenge.to_owned(),
            nonce: get("nonce").map(str::to_owned),
            subject: subject.to_owned(),
            groups: get("groups").map(|g| {
                g.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            }),
            expires: Instant::now() + CODE_TTL,
        },
    );
    let iss = s.cfg.issuer.trim_end_matches('/');
    Redirect::to(&with_query(
        redirect,
        &[("code", &code), ("state", state), ("iss", iss)],
    ))
    .into_response()
}

fn token_error(status: StatusCode, error: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "error": error })),
    )
        .into_response()
}

/// Client credentials from HTTP Basic, with form-encoded parts.
fn client_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    let decode = |s: &str| {
        url::form_urlencoded::parse(format!("x={s}").as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
    };
    let basic = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))?;
    let raw = base64::engine::general_purpose::STANDARD.decode(basic).ok()?;
    let text = String::from_utf8(raw).ok()?;
    let (id, secret) = text.split_once(':')?;
    Some((decode(id)?, decode(secret)?))
}

async fn token(
    State(s): State<Shared>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let authenticated = client_credentials(&headers)
        .is_some_and(|(id, secret)| id == s.cfg.client_id && secret == s.cfg.client_secret);
    if !authenticated {
        return token_error(StatusCode::UNAUTHORIZED, "invalid_client");
    }
    if form.get("grant_type").map(String::as_str) != Some("authorization_code") {
        return token_error(StatusCode::BAD_REQUEST, "unsupported_grant_type");
    }
    // Removing the code first makes it single use even when the rest of the request fails.
    let grant = form
        .get("code")
        .and_then(|c| s.codes.lock().unwrap_or_else(|p| p.into_inner()).remove(c));
    let Some(grant) = grant.filter(|g| g.expires > Instant::now()) else {
        return token_error(StatusCode::BAD_REQUEST, "invalid_grant");
    };
    let verifier = form.get("code_verifier").map(String::as_str).unwrap_or_default();
    let pkce_ok = !verifier.is_empty() && b64(&sha2::Sha256::digest(verifier.as_bytes())) == grant.challenge;
    if grant.client_id != s.cfg.client_id || form.get("redirect_uri") != Some(&grant.redirect_uri) || !pkce_ok
    {
        return token_error(StatusCode::BAD_REQUEST, "invalid_grant");
    }
    let iat = now();
    let mut claims = json!({
        "iss": s.cfg.issuer.trim_end_matches('/'),
        "sub": grant.subject,
        "aud": s.cfg.client_id,
        "iat": iat,
        "exp": iat + TOKEN_TTL,
        "email": format!("{}@example.test", grant.subject),
        "name": grant.subject,
    });
    if let Some(nonce) = grant.nonce {
        claims["nonce"] = json!(nonce);
    }
    if let Some(groups) = grant.groups {
        claims["groups"] = json!(groups);
    }
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some(KID.into());
    let Ok(id_token) = jsonwebtoken::encode(&header, &claims, &s.key) else {
        return token_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error");
    };
    let body = json!({
        "access_token": b64(&rand::random::<[u8; 32]>()),
        "token_type": "Bearer",
        "expires_in": TOKEN_TTL,
        "id_token": id_token,
    });
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// Redirects only to a registered redirect's origin, so it cannot be used as an open redirect.
async fn end_session(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let origin = |u: &str| url::Url::parse(u).ok().map(|u| u.origin().ascii_serialization());
    if let Some(target) = q.get("post_logout_redirect_uri") {
        let allowed =
            origin(target).is_some_and(|o| s.cfg.redirects.iter().any(|r| origin(r).as_ref() == Some(&o)));
        if allowed {
            return Redirect::to(target).into_response();
        }
    }
    Html("<!doctype html><title>Signed out</title><p>Signed out.</p>").into_response()
}

fn usage() -> String {
    "usage: fixtures oidc --listen <addr> --issuer <url> --client-id <id> --client-secret <s> \
     --redirect <uri> [--redirect <uri>...] [--subject <sub>...]"
        .into()
}

/// `fixtures oidc ...`: parse flags and serve until interrupted.
pub async fn run(args: &[String]) -> Result<(), String> {
    let mut flags: HashMap<&str, Vec<String>> = HashMap::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it.next().ok_or_else(usage)?;
        flags.entry(flag.as_str()).or_default().push(value.clone());
    }
    let one = |name: &str| flags.get(name).and_then(|v| v.last().cloned()).ok_or_else(usage);
    let mut subjects = flags.get("--subject").cloned().unwrap_or_default();
    if subjects.is_empty() {
        subjects = vec!["operator-1".into(), "user-1".into(), "user-2".into()];
    }
    let cfg = IssuerConfig {
        issuer: one("--issuer")?,
        client_id: one("--client-id")?,
        client_secret: one("--client-secret")?,
        redirects: flags.get("--redirect").cloned().ok_or_else(usage)?,
        subjects,
    };
    let listen = one("--listen")?;
    let app = router(cfg, &generate_key()?)?;
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    eprintln!("fixture OIDC issuer listening on {listen}");
    axum::serve(listener, app).await.map_err(|e| e.to_string())
}
