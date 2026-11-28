//! OIDC relying party: discovery, JWKS, code exchange and ID token validation.
//!
//! The HTTP client has fixed timeouts, follows no redirects and never retries. Discovery and
//! keys are cached; an unknown `kid` triggers at most one key refetch every 30 seconds, and
//! no lock is held during a fetch.

use std::time::{Duration, Instant};

use base64::Engine;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, jwk::JwkSet};
use kernel::{ApiError, Code, Config, secret::Secret};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::Digest;
use tokio::sync::Mutex;

const DISCOVERY_TTL: Duration = Duration::from_secs(3600);
const JWKS_REFETCH_GAP: Duration = Duration::from_secs(30);
const MAX_BODY: usize = 256 * 1024;
const CLOCK_LEEWAY: u64 = 60;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Discovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    pub end_session_endpoint: Option<String>,
}

#[derive(Default)]
struct Cache {
    discovery: Option<(Discovery, Instant)>,
    jwks: Option<(JwkSet, Instant)>,
    /// When a JWKS fetch last started; spaces refetches even while one is in flight.
    jwks_attempt: Option<Instant>,
}

pub(crate) struct Oidc {
    http: reqwest::Client,
    issuer: String,
    client_id: String,
    client_secret: Option<Secret>,
    scopes: String,
    end_session_override: Option<String>,
    groups_claim: Option<String>,
    cache: Mutex<Cache>,
}

/// Claims this crate reads from a validated ID token.
#[derive(Debug, Deserialize)]
pub(crate) struct IdClaims {
    pub sub: String,
    pub nonce: Option<String>,
    pub iat: u64,
    pub azp: Option<String>,
    pub aud: serde_json::Value,
    pub email: Option<String>,
    pub name: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn upstream() -> ApiError {
    ApiError::new(Code::UpstreamFailed)
}

fn sign_in_failed() -> ApiError {
    ApiError::with_message(Code::Unauthenticated, "Sign-in failed. Start again.")
}

/// PKCE S256 challenge for a verifier.
pub(crate) fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()))
}

impl Oidc {
    pub async fn new(config: &Config) -> Result<Self, String> {
        let client_secret = match &config.oidc.client_secret {
            Some(r) => Some(r.resolve_blocking_pool().await.map_err(|e| e.to_string())?),
            None => None,
        };
        // No proxy from the environment: sign-in traffic, the client secret included, goes
        // straight to the configured issuer. Its address is operator configuration, so the
        // connection egress resolver (`resources::egress::Pinned`) does not apply.
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|e| format!("cannot build the OIDC client: {e}"))?;
        Ok(Self {
            http,
            issuer: config.oidc.issuer.trim_end_matches('/').to_owned(),
            client_id: config.oidc.client_id.clone(),
            client_secret,
            scopes: config.oidc.scopes.join(" "),
            end_session_override: config.oidc.end_session_endpoint.clone(),
            groups_claim: config.oidc.groups_claim.clone(),
            cache: Mutex::new(Cache::default()),
        })
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Extract valid group IDs from the configured `oidc.groups_claim`, or `None` when OIDC group
    /// sync is disabled. When enabled, an absent, null, or non-array claim returns `Some(vec![])`
    /// so stale OIDC memberships are revoked cleanly (fail closed).
    pub fn extract_groups(&self, claims: &IdClaims) -> Option<Vec<String>> {
        const MAX_OIDC_GROUPS: usize = 200;
        let claim_name = self.groups_claim.as_deref()?;
        let Some(val) = claims.extra.get(claim_name) else {
            return Some(Vec::new());
        };
        if val.is_null() {
            return Some(Vec::new());
        }
        let Some(arr) = val.as_array() else {
            tracing::warn!(
                claim = claim_name,
                "OIDC groups claim is not an array; treating as empty"
            );
            return Some(Vec::new());
        };
        let mut out = Vec::new();
        for item in arr.iter().take(1000) {
            if out.len() >= MAX_OIDC_GROUPS {
                break;
            }
            if let Some(s) = item.as_str()
                && kernel::id::is_valid_id(s)
                && !out.iter().any(|existing: &String| existing == s)
            {
                out.push(s.to_owned());
            }
        }
        Some(out)
    }

    async fn read_json<T: DeserializeOwned>(mut resp: reqwest::Response) -> Result<T, ApiError> {
        if !resp.status().is_success() {
            tracing::warn!(status = %resp.status(), "OIDC endpoint returned an error status");
            return Err(upstream());
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|_| upstream())? {
            if body.len() + chunk.len() > MAX_BODY {
                return Err(upstream());
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|e| {
            tracing::warn!(error = %e, "OIDC endpoint returned malformed JSON");
            upstream()
        })
    }

    async fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<T, ApiError> {
        let resp = self.http.get(url).send().await.map_err(|e| {
            tracing::warn!(error = %e, "OIDC request failed");
            upstream()
        })?;
        Self::read_json(resp).await
    }

    pub async fn discovery(&self) -> Result<Discovery, ApiError> {
        if let Some((d, at)) = &self.cache.lock().await.discovery
            && at.elapsed() < DISCOVERY_TTL
        {
            return Ok(d.clone());
        }
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        let d: Discovery = self.get_json(&url).await?;
        if d.issuer.trim_end_matches('/') != self.issuer {
            tracing::warn!("OIDC discovery issuer does not match configuration");
            return Err(upstream());
        }
        self.cache.lock().await.discovery = Some((d.clone(), Instant::now()));
        Ok(d)
    }

    pub fn authorize_url(
        &self,
        d: &Discovery,
        redirect_uri: &str,
        state: &str,
        nonce: &str,
        challenge: &str,
    ) -> Result<String, ApiError> {
        let mut url = url::Url::parse(&d.authorization_endpoint).map_err(|_| upstream())?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", &self.scopes)
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(url.into())
    }

    /// RP-initiated logout URL, when the issuer or configuration names an endpoint.
    pub async fn end_session_url(&self, post_logout_redirect_uri: &str) -> Option<String> {
        // The configured endpoint overrides discovery; discovery fills in when none is configured.
        let endpoint = match &self.end_session_override {
            Some(e) => e.clone(),
            None => self.discovery().await.ok()?.end_session_endpoint?,
        };
        let mut url = url::Url::parse(&endpoint).ok()?;
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("post_logout_redirect_uri", post_logout_redirect_uri)
            // Cognito's /logout reads `logout_uri` instead of the standard parameter.
            .append_pair("logout_uri", post_logout_redirect_uri);
        Some(url.into())
    }

    /// Exchange an authorization code and return the validated ID token claims.
    pub async fn exchange(
        &self,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
        nonce: &str,
    ) -> Result<IdClaims, ApiError> {
        #[derive(Deserialize)]
        struct TokenResponse {
            id_token: Option<String>,
            token_type: Option<String>,
        }
        let d = self.discovery().await?;
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
            ("client_id", self.client_id.as_str()),
        ];
        let mut req = self.http.post(&d.token_endpoint).form(&form);
        if let Some(secret) = &self.client_secret {
            req = req.basic_auth(form_encode(&self.client_id), Some(form_encode(secret.expose())));
        }
        let resp = req.send().await.map_err(|e| {
            tracing::warn!(error = %e, "OIDC token request failed");
            upstream()
        })?;
        if resp.status().is_client_error() {
            // A rejected code, verifier or client: the sign-in itself failed.
            tracing::warn!(status = %resp.status(), "OIDC token endpoint refused the code");
            return Err(sign_in_failed());
        }
        let tokens: TokenResponse = Self::read_json(resp).await?;
        if !tokens
            .token_type
            .is_some_and(|t| t.eq_ignore_ascii_case("bearer"))
        {
            return Err(upstream());
        }
        let id_token = tokens.id_token.ok_or_else(upstream)?;
        self.validate(&d, &id_token, nonce).await
    }

    async fn key_for(&self, d: &Discovery, kid: Option<&str>) -> Result<DecodingKey, ApiError> {
        let find = |set: &JwkSet| match kid {
            Some(k) => set.find(k).cloned(),
            None if set.keys.len() == 1 => set.keys.first().cloned(),
            None => None,
        };
        {
            // The lock is never held across the network fetch below.
            let mut cache = self.cache.lock().await;
            if let Some(j) = cache.jwks.as_ref().and_then(|(set, _)| find(set)) {
                return DecodingKey::from_jwk(&j).map_err(|_| sign_in_failed());
            }
            if cache
                .jwks_attempt
                .is_some_and(|at| at.elapsed() < JWKS_REFETCH_GAP)
            {
                return Err(sign_in_failed());
            }
            cache.jwks_attempt = Some(Instant::now());
        }
        let set: JwkSet = self.get_json(&d.jwks_uri).await?;
        let found = find(&set);
        self.cache.lock().await.jwks = Some((set, Instant::now()));
        let jwk = found.ok_or_else(sign_in_failed)?;
        DecodingKey::from_jwk(&jwk).map_err(|_| sign_in_failed())
    }

    async fn validate(&self, d: &Discovery, id_token: &str, nonce: &str) -> Result<IdClaims, ApiError> {
        let header = jsonwebtoken::decode_header(id_token).map_err(|_| sign_in_failed())?;
        if header.alg != Algorithm::RS256 {
            return Err(sign_in_failed());
        }
        let key = self.key_for(d, header.kid.as_deref()).await?;
        let mut v = Validation::new(Algorithm::RS256);
        v.set_issuer(&[d.issuer.as_str()]);
        v.set_audience(&[self.client_id.as_str()]);
        v.set_required_spec_claims(&["exp", "iat", "iss", "aud", "sub"]);
        v.leeway = CLOCK_LEEWAY;
        let claims = jsonwebtoken::decode::<IdClaims>(id_token, &key, &v)
            .map_err(|e| {
                tracing::warn!(error = %e, "ID token rejected");
                sign_in_failed()
            })?
            .claims;
        let now = jsonwebtoken::get_current_timestamp();
        let nonce_ok = claims
            .nonce
            .as_deref()
            .is_some_and(|n| crate::session::constant_time_eq(n.as_bytes(), nonce.as_bytes()));
        let multi_aud = claims.aud.as_array().is_some_and(|a| a.len() > 1);
        let azp_ok = !multi_aud || claims.azp.as_deref() == Some(self.client_id.as_str());
        if !nonce_ok || claims.iat > now + CLOCK_LEEWAY || !azp_ok || claims.sub.is_empty() {
            tracing::warn!("ID token nonce, iat, azp or sub check failed");
            return Err(sign_in_failed());
        }
        Ok(claims)
    }
}

/// RFC 6749 section 2.3.1: client credentials are form-encoded before HTTP Basic.
fn form_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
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
}
