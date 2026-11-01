//! SigV4 for Bedrock Knowledge Bases, with `aws-sigv4` (already in the tree through the AWS SDK).
//! Credentials come from the AWS default chain (the EC2 instance role, read from instance
//! metadata by `aws-config`, the same exception the Bedrock model adapter uses) and are kept until
//! five minutes before they expire. The signed request itself goes through the middleware's own
//! egress-pinned client. Secrets, signatures and tokens are never logged.

use std::time::{Duration, SystemTime};

use aws_credential_types::{Credentials, provider::ProvideCredentials};
use aws_sigv4::{
    http_request::{SignableBody, SignableRequest, SigningSettings, sign as sigv4_sign},
    sign::v4,
};
use tokio::sync::OnceCell;

/// The signing name of `bedrock-agent-runtime`, as the SDK's (`bedrock`).
const SERVICE: &str = "bedrock";

/// The key id fixture credentials carry, so tests can tell a signed request.
pub const FIXTURE_KEY_ID: &str = "AKIDMWFIXTURE";

static CHAIN: OnceCell<aws_config::default_provider::credentials::DefaultCredentialsChain> =
    OnceCell::const_new();
/// The last credentials fetched. The lock is held only to read or replace them, never across a
/// fetch, so one slow metadata call does not stall other searches holding fresh credentials.
static HELD: std::sync::Mutex<Option<Credentials>> = std::sync::Mutex::new(None);

/// The host role's credentials, refreshed five minutes before they expire. `fixture`: a test
/// double on loopback with `dev_fixture_providers` on gets fixed fixture credentials instead.
pub async fn credentials(fixture: bool) -> Result<Credentials, &'static str> {
    if fixture {
        return Ok(Credentials::new(
            FIXTURE_KEY_ID,
            "mw-fixture-secret",
            None,
            None,
            "fixture",
        ));
    }
    let fresh = |c: &Credentials| {
        c.expiry()
            .is_none_or(|e| e > SystemTime::now() + Duration::from_secs(300))
    };
    let cached = HELD
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .filter(|c| fresh(c));
    if let Some(c) = cached {
        return Ok(c);
    }
    let chain = CHAIN
        .get_or_init(|| async {
            aws_config::default_provider::credentials::DefaultCredentialsChain::builder()
                .build()
                .await
        })
        .await;
    let c = chain
        .provide_credentials()
        .await
        .map_err(|_| "aws credentials unavailable")?;
    *HELD.lock().unwrap_or_else(|p| p.into_inner()) = Some(c.clone());
    Ok(c)
}

/// The headers that sign a JSON `POST` of `body` to `url`: `authorization`, `x-amz-date` and,
/// for temporary credentials, `x-amz-security-token`.
pub fn sign(
    creds: &Credentials,
    region: &str,
    url: &str,
    body: &[u8],
    time: SystemTime,
) -> Result<Vec<(String, String)>, &'static str> {
    let identity = creds.clone().into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name(SERVICE)
        .time(time)
        .settings(SigningSettings::default())
        .build()
        .map_err(|_| "sigv4 parameters")?
        .into();
    let headers = [("content-type", "application/json")];
    let request = SignableRequest::new("POST", url, headers.into_iter(), SignableBody::Bytes(body))
        .map_err(|_| "sigv4 request")?;
    let (instructions, _) = sigv4_sign(request, &params)
        .map_err(|_| "sigv4 signing failed")?
        .into_parts();
    Ok(instructions
        .headers()
        .map(|(n, v)| (n.to_owned(), v.to_owned()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_signed_for_bedrock_in_the_region() {
        let creds = Credentials::new("AKIDEXAMPLE", "secret", Some("session".into()), None, "test");
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_793_318_400); // 2026-10-30T00:00:00Z
        let url = "https://bedrock-agent-runtime.us-west-2.amazonaws.com/knowledgebases/KB12345678/retrieve";
        let headers = sign(&creds, "us-west-2", url, b"{}", at).expect("signed");
        let get = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
        let auth = get("authorization").expect("authorization");
        assert!(
            auth.starts_with(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261030/us-west-2/bedrock/aws4_request, SignedHeaders="
            ),
            "{auth}"
        );
        assert!(auth.contains("content-type") && auth.contains("host"), "{auth}");
        assert_eq!(get("x-amz-date"), Some("20261030T000000Z"));
        assert_eq!(get("x-amz-security-token"), Some("session"));
        let again = sign(&creds, "us-west-2", url, b"{}", at).expect("signed");
        assert_eq!(headers, again, "deterministic for a fixed time");
        let other = sign(&creds, "us-west-2", url, b"{\"a\":1}", at).expect("signed");
        assert_ne!(headers, other, "the body is signed");
    }
}
