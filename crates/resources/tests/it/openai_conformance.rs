//! OpenAI-compatible adapter against the protocol fixture, through the paid routes: wire
//! shape per preset, usage from the final chunk, and charge evidence. Only a request that
//! provably never left (connect refused, DNS failure, egress refusal) releases without charge;
//! every status, mid-stream failure and timeout is `unresolved`.

use crate::common::{
    Env,
    connections::{closed_port, counting_listener, openai_server},
    env, unique,
};
use axum::http::StatusCode;
use serde_json::{Value, json};

/// `model_timeout_secs` below: the provider read timeout and the request deadline.
const MODEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

fn budget_env_tune(l: &mut kernel::config::Limits) {
    l.model_timeout_secs = MODEL_TIMEOUT.as_secs();
    l.request_timeout_secs = 10;
}

async fn ready() -> Env {
    let e = env(budget_env_tune).await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    e
}

fn model(dims: u32) -> Value {
    json!({
        "generate": { "model": "fixture-chat" },
        "embed": { "model": "fixture-embed", "version": "1", "dimensions": dims },
        "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 },
    })
}

fn private(base_url: &str) -> Value {
    json!({ "id": unique("c-"), "display_name": "conn", "protocol": "openai_compatible", "preset": "vllm",
            "base_url": base_url, "allow_private_network": true })
}

#[tokio::test]
async fn azure_and_bearer_presets_stream_and_settle_with_provider_usage() {
    let e = ready().await;
    let (origin, rec) = openai_server().await;
    let key = e.secret_value("azure-key", "azure-test-key");
    let res = e
        .connected_model(
            json!({ "id": unique("az-"), "display_name": "Azure", "protocol": "openai_compatible",
                    "preset": "azure_openai", "base_url": format!("{origin}/openai/v1"), "api_version": "preview",
                    "auth": { "kind": "api_key_header", "secret": key }, "allow_private_network": true }),
            model(16),
        )
        .await;

    let (s, events, id) = e.generate(&res, "tell me").await;
    assert_eq!(s, StatusCode::OK);
    let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.first(), Some(&"start"));
    assert_eq!(names.last(), Some(&"done"), "{events:?}");
    let text: String = events
        .iter()
        .filter(|(n, _)| n == "delta")
        .filter_map(|(_, d)| d["text"].as_str())
        .collect();
    assert_eq!(text, "Fixture answer: tell me ");
    let usage = &events.iter().find(|(n, _)| n == "usage").unwrap().1;
    // "tell me" = 7 chars -> 2 tokens in; 4 words out; cost 2*1 + 4*2 micros.
    assert_eq!(
        (usage["input_tokens"].as_i64(), usage["output_tokens"].as_i64()),
        (Some(2), Some(4)),
        "{usage}"
    );
    assert_eq!(usage["cost_micros"].as_i64(), Some(10));
    assert_eq!(e.wait_terminal(id.unwrap()).await.0, "settled");

    let (s, v) = e.embed(&res, &["one", "two"]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["embeddings"].as_array().unwrap().len(), 2);
    assert_eq!(v["embeddings"][0].as_array().unwrap().len(), 16);
    assert_eq!(v["usage"]["state"], "settled", "{v}");

    let seen = rec.all();
    assert_eq!(seen.len(), 2);
    let chat = &seen[0];
    assert_eq!(chat.path, "/openai/v1/chat/completions");
    assert_eq!(
        (chat.api_key.as_deref(), chat.authorization.as_deref()),
        (Some("azure-test-key"), None)
    );
    assert_eq!(chat.api_version.as_deref(), Some("preview"));
    // Azure and OpenAI take max_completion_tokens; reasoning models refuse max_tokens.
    assert_eq!(chat.body["max_completion_tokens"], 16);
    assert!(chat.body.get("max_tokens").is_none());
    assert_eq!(chat.body["stream"], true);
    assert_eq!(chat.body["stream_options"]["include_usage"], true);
    assert_eq!(chat.body["model"], "fixture-chat");
    assert_eq!(seen[1].body["dimensions"], 16, "azure sends dimensions");

    // Bearer auth through a preset that does not send dimensions (the fixture defaults to 8).
    // A credential over http is allowed only to a loopback IP literal, never to a name.
    let (origin, rec) = openai_server().await;
    let by_name = origin.replace("127.0.0.1", "localhost");
    let token = e.secret_value("vllm-token", "vllm-test-token");
    let mut conn = private(&format!("{by_name}/v1"));
    conn["auth"] = json!({ "kind": "bearer", "secret": token });
    let (s, v) = e.create_connection(conn.clone()).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    conn["id"] = json!(unique("c-"));
    conn["base_url"] = json!(format!("{origin}/v1"));
    let res = e.connected_model(conn, model(8)).await;
    let (s, v) = e.embed(&res, &["hello"]).await;
    assert_eq!(
        (s, v["usage"]["state"].as_str()),
        (StatusCode::OK, Some("settled")),
        "{v}"
    );
    let (s, events, _) = e.generate(&res, "hello").await;
    assert_eq!(
        (s, events.last().map(|(n, _)| n.as_str())),
        (StatusCode::OK, Some("done"))
    );
    let seen = rec.all();
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer vllm-test-token"));
    assert!(seen[0].body.get("dimensions").is_none());
    assert_eq!(seen[0].api_version, None);
    assert_eq!(seen[1].body["max_tokens"], 16, "vllm keeps max_tokens");
    assert!(seen[1].body.get("max_completion_tokens").is_none());

    // An unpriced call on a keyless private connection, addressed by name: admitted under the
    // pricing exemption, it connects through the private-only resolver, which allows loopback.
    // An app with a cost limit refuses unpriced calls, so the limit is lifted first.
    e.budget(1_000_000, None, 50).await;
    let mut unpriced = model(8);
    unpriced.as_object_mut().unwrap().remove("pricing");
    let res = e
        .connected_model(private(&format!("{by_name}/v1")), unpriced)
        .await;
    let (s, v) = e.embed(&res, &["hello"]).await;
    assert_eq!(
        (s, v["usage"]["state"].as_str()),
        (StatusCode::OK, Some("settled")),
        "{v}"
    );
}

#[tokio::test]
async fn provider_failures_after_sending_are_unresolved() {
    let e = ready().await;
    let (origin, rec) = openai_server().await;
    let res = e
        .connected_model(private(&format!("{origin}/v1")), model(8))
        .await;
    let cases = [
        ("[[status-400]] x", "provider_error"),
        ("[[status-429]] x", "provider_error"),
        ("[[status-500]] x", "provider_error"),
        ("one two three [[fail-mid]]", "provider_error"),
        ("[[finish-error]] x", "provider_error"),
        ("[[no-usage]] x", "no_usage"),
        // A hang ends at whichever fires first, the provider read timeout or the request
        // deadline (both `MODEL_TIMEOUT`); either leaves the charge unresolved.
        ("[[hang]] x", "deadline|provider_error"),
    ];
    for (i, (prompt, reason)) in cases.into_iter().enumerate() {
        let started = std::time::Instant::now();
        let (s, events, id) = e.generate(&res, prompt).await;
        let elapsed = started.elapsed();
        let deltas = events.iter().filter(|(n, _)| n == "delta").count();
        // The hang waited out the timeout without output; a mid-stream failure streamed first
        // and ended well before it, so the two are not the same failure.
        if prompt.contains("[[hang]]") {
            assert!(elapsed >= MODEL_TIMEOUT, "{prompt}: ended after {elapsed:?}");
            assert_eq!(deltas, 0, "{prompt}: {events:?}");
        } else if prompt.contains("[[fail-mid]]") {
            assert!(elapsed < MODEL_TIMEOUT, "{prompt}: took {elapsed:?}");
            assert!(deltas > 0, "{prompt}: {events:?}");
        }
        assert_eq!(s, StatusCode::OK, "{prompt}");
        // A stream that ends normally without usage is `done` for the client, `unresolved`
        // in the ledger.
        let last = if reason == "no_usage" { "done" } else { "error" };
        assert_eq!(
            events.last().map(|(n, _)| n.as_str()),
            Some(last),
            "{prompt}: {events:?}"
        );
        let (state, why) = e.wait_terminal(id.unwrap()).await;
        assert_eq!(state, "unresolved", "{prompt}");
        let why = why.unwrap_or_default();
        assert!(reason.split('|').any(|r| r == why), "{prompt}: {why}");
        assert_eq!(rec.total(), i + 1, "{prompt} reached the provider once");
    }
    let (s, v) = e.embed(&res, &["[[fail]]"]).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("upstream_failed")),
        "{v}"
    );
    let (state, _) = e.wait_terminal(e.only_op(&res).await).await;
    assert_eq!(state, "unresolved");
}

#[tokio::test]
async fn closed_port_is_non_ephemeral_and_refuses_connections_across_ephemeral_binds() {
    let port = closed_port();
    assert!(
        port < 32_768,
        "closed port {port} must stay outside ephemeral ranges"
    );
    let mut held = Vec::with_capacity(64);
    for _ in 0..64 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral");
        let bound = l.local_addr().expect("addr").port();
        assert_ne!(bound, port, "ephemeral bind must not collide with closed_port");
        held.push(l);
    }
    let err = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect_err("closed port must refuse connections");
    assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);
}

#[tokio::test]
async fn requests_that_never_left_release_without_charge() {
    let e = ready().await;
    let port = closed_port();
    let (origin, rec) = openai_server().await;
    let (listener_port, accepts) = counting_listener().await;
    let refused_endpoints = [
        // Connection refused.
        private(&format!("http://127.0.0.1:{port}/v1")),
        // Egress policy at resolve time: localhost is loopback and the flag is off. A live
        // listener sits on the port, so only the resolver can keep this from connecting.
        json!({ "id": unique("c-"), "display_name": "c", "protocol": "openai_compatible",
                "base_url": format!("https://localhost:{listener_port}/v1") }),
        // DNS failure.
        json!({ "id": unique("c-"), "display_name": "c", "protocol": "openai_compatible",
                "base_url": "https://mw-catalog-test.invalid/v1" }),
    ];
    for conn in refused_endpoints {
        let res = e.connected_model(conn.clone(), model(8)).await;
        let (_, events, id) = e.generate(&res, "hello").await;
        assert_eq!(events.last().map(|(n, _)| n.as_str()), Some("error"), "{conn}");
        assert_eq!(
            e.wait_terminal(id.unwrap()).await.0,
            "released_no_charge",
            "{conn}"
        );
        let (_, v) = e.embed(&res, &["hello"]).await;
        assert_eq!(v["error"]["code"], "upstream_failed", "{conn}: {v}");
        assert_eq!(
            e.wait_terminal(e.only_op(&res).await).await.0,
            "released_no_charge",
            "{conn}"
        );
    }
    assert_eq!(rec.total(), 0, "nothing reached the fixture");
    assert_eq!(
        accepts.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the egress resolver refused localhost before any connection"
    );

    // A disabled connection refuses before reserving; re-enabling and repointing it takes effect
    // on the next request without retiring the resource.
    let conn = private(&format!("http://127.0.0.1:{port}/v1"));
    let id = conn["id"].as_str().unwrap().to_owned();
    let res = e.connected_model(conn, model(8)).await;
    let path = format!("/api/v1/admin/connections/{id}");
    let (s, _) = e.call("PATCH", &path, &[], json!({ "enabled": false })).await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = e.embed(&res, &["hello"]).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("unavailable")),
        "{v}"
    );
    let ops: i64 = sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE resource_id = $1")
        .bind(&res)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!(ops, 0, "nothing reserved for a disabled connection");
    let (s, _) = e
        .call(
            "PATCH",
            &path,
            &[],
            json!({ "enabled": true, "base_url": format!("{origin}/v1") }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = e.embed(&res, &["hello"]).await;
    assert_eq!(
        (s, v["usage"]["state"].as_str()),
        (StatusCode::OK, Some("settled")),
        "{v}"
    );
    assert_eq!(rec.total(), 1);
}
