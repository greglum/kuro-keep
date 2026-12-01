//! The exchange against the fixture upstream, without a database. Routes, authorization and audit
//! are covered by `mcp_upstreams` in the server tests.

#[allow(dead_code)]
#[path = "../../../fixtures/src/mcp.rs"]
mod fixture;
#[path = "../../../fixtures/src/serve.rs"]
mod serve;

use std::{path::Path, time::Duration};

use super::{Failure, answer, client};
use crate::mcp_upstreams::Settings;

/// Discovery with a bearer credential in `dir`.
async fn discover(dir: &Path, url: String, allow_private_network: bool) -> Result<client::Found, Failure> {
    let secret = format!("file:{}/token", dir.display());
    let settings = Settings {
        endpoint_url: url,
        auth: serde_json::from_value(serde_json::json!({ "kind": "bearer", "secret": secret }))
            .expect("auth"),
        allow_private_network,
    };
    let limit = Duration::from_secs(1);
    let upstream = client::Upstream::new(&settings, dir, limit).await?;
    upstream.discover(tokio::time::Instant::now() + limit).await
}

#[tokio::test]
async fn a_hostile_upstream_fails_bounded() {
    let dir = std::env::temp_dir().join(format!("mw-mcp-discovery-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(dir.join("token"), "discovery-token-5d2e").expect("token");
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let found = discover(&dir, format!("http://{addr}/pages"), true)
        .await
        .expect("control");
    let names: Vec<_> = found.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!((names, found.pages), (vec!["alpha", "beta"], 2));

    for (case, want, calls) in [
        ("redirect", Failure::Http, 1),
        ("oversize", Failure::Unreadable, 1),
        ("old", Failure::Revision, 1),
        ("slow", Failure::Timeout, 3),
        ("cycle", Failure::Cursor, 5),
        ("bad-cursor", Failure::Cursor, 3),
        ("endless", Failure::Limit, 2 + client::MAX_PAGES),
        ("many", Failure::Limit, 3),
        ("long", Failure::Tool, 3),
        ("rpc-error", Failure::RpcError, 3),
        ("echo", Failure::CredentialEcho, 3),
    ] {
        let before = rec.total();
        let got = discover(&dir, format!("http://{addr}/{case}"), true).await;
        assert_eq!(got.err(), Some(want), "{case}");
        let seen = rec.all().split_off(before);
        assert!(seen.iter().all(|s| s.path == format!("/{case}")), "{seen:?}");
        assert_eq!(seen.len(), calls, "{case}: {seen:?}");
    }

    // A name that resolves to a refused address is refused before any connection.
    let before = rec.total();
    let got = discover(&dir, format!("https://localhost:{}/pages", addr.port()), false).await;
    assert_eq!(got.err(), Some(Failure::NotConnected));
    assert_eq!(rec.total(), before);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_a_whole_answer_to_this_request_is_read() {
    let read = |body: &str| answer::json(body.as_bytes(), 2).err();
    // Surrounding JSON whitespace is allowed; some encoders end with a newline.
    assert_eq!(
        read("\r\n {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\t \n"),
        None
    );
    for bad in [
        r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":"2","result":{}}"#,
        r#"{"id":2,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":2,"result":{},"error":{}}"#,
        r#"{"jsonrpc":"2.0","id":2,"result":{"$serde_json::private::RawValue":"{}"}}"#,
        r#"[{"jsonrpc":"2.0","id":2,"result":{}}]"#,
    ] {
        assert_eq!(read(bad), Some(Failure::Malformed), "{bad}");
    }
    let cut = "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n";
    assert_eq!(
        answer::event_stream(cut.as_bytes(), 2).err(),
        Some(Failure::Malformed)
    );
}
