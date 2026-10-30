//! Charge-evidence checks shared by the protocol conformance suites (`*_conformance.rs`).

use serde_json::Value;
use uuid::Uuid;

use super::{Env, connections::closed_port};

/// The text of a generate stream's `delta` events.
pub fn text(events: &[(String, Value)]) -> String {
    events
        .iter()
        .filter(|(n, _)| n == "delta")
        .filter_map(|(_, d)| d["text"].as_str())
        .collect()
}

/// A stream that ended `done` and settled. Returns the client's usage event.
pub async fn settled(e: &Env, events: &[(String, Value)], id: Option<Uuid>) -> Value {
    let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.first(), Some(&"start"), "{events:?}");
    assert_eq!(names.last(), Some(&"done"), "{events:?}");
    assert_eq!(e.wait_terminal(id.expect("request id")).await.0, "settled");
    events
        .iter()
        .find(|(n, _)| n == "usage")
        .map(|(_, u)| u.clone())
        .expect("usage event")
}

/// Each prompt reaches the provider exactly once and ends `unresolved` with one of its
/// `|`-separated reasons. A stream that ends normally without usage is `done` for the client.
pub async fn unresolved(e: &Env, res: &str, cases: &[(&str, &str)], total: &dyn Fn() -> usize) {
    for (prompt, reason) in cases {
        let before = total();
        let (_, events, id) = e.generate(res, prompt).await;
        let last = if *reason == "no_usage" { "done" } else { "error" };
        assert_eq!(
            events.last().map(|(n, _)| n.as_str()),
            Some(last),
            "{prompt}: {events:?}"
        );
        let (state, why) = e.wait_terminal(id.expect("request id")).await;
        assert_eq!(state, "unresolved", "{prompt}");
        let why = why.unwrap_or_default();
        assert!(reason.split('|').any(|r| r == why), "{prompt}: {why}");
        assert_eq!(total(), before + 1, "{prompt} reached the provider once");
    }
}

/// A connection whose port refuses connections: generate (and embed, when `embed`) fail with
/// `upstream_failed` and release without charge.
pub async fn refused_releases(e: &Env, mut connection: Value, model: Value, embed: bool) {
    let port = closed_port().await;
    connection["base_url"] = Value::String(format!("http://127.0.0.1:{port}{}", base_path(&connection)));
    let res = e.connected_model(connection, model).await;
    let (_, events, id) = e.generate(&res, "hello").await;
    assert_eq!(events.last().map(|(n, _)| n.as_str()), Some("error"));
    assert_eq!(
        e.wait_terminal(id.expect("request id")).await.0,
        "released_no_charge"
    );
    if embed {
        let (_, v) = e.embed(&res, &["hello"]).await;
        assert_eq!(v["error"]["code"], "upstream_failed", "{v}");
        assert_eq!(
            e.wait_terminal(e.only_op(&res).await).await.0,
            "released_no_charge"
        );
    }
}

fn base_path(connection: &Value) -> String {
    connection["base_url"]
        .as_str()
        .and_then(|u| url::Url::parse(u).ok())
        .map(|u| u.path().trim_end_matches('/').to_owned())
        .unwrap_or_default()
}
