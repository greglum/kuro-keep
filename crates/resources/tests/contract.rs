#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! The round 4 contract through the app and operator routes: the capability matrix, refused
//! options (`422 unsupported_option` with the field), namespaced provider options reaching the
//! provider, native values beside normalized ones, and `field`/`fix` on each refusal class.

mod common;

use axum::http::StatusCode;
use common::{Env, connections::openai_server, env, key, unique};
use serde_json::{Value, json};

async fn ready() -> Env {
    let e = env(|_| {}).await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    e
}

/// An OpenAI-preset resource on the fixture; `flags` are its enabled provider options.
async fn openai_resource(e: &Env, origin: &str, flags: &[&str]) -> String {
    let token = e.secret_value(&unique("openai-key"), "openai-test-key");
    e.connected_model(
        json!({ "id": unique("oa-"), "display_name": "OpenAI", "protocol": "openai_compatible",
                "preset": "openai", "base_url": format!("{origin}/v1"),
                "auth": { "kind": "bearer", "secret": token }, "allow_private_network": true }),
        json!({
            "generate": { "model": "fixture-chat", "provider_options": flags },
            "embed": { "model": "fixture-embed", "version": "1", "dimensions": 8 },
            "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 },
        }),
    )
    .await
}

fn err(v: &Value) -> (&str, &str, bool) {
    (
        v["error"]["code"].as_str().unwrap_or_default(),
        v["error"]["field"].as_str().unwrap_or_default(),
        v["error"]["fix"].is_string(),
    )
}

fn body(extra: Value) -> Value {
    let mut b = json!({ "messages": [{ "role": "user", "content": "hi" }], "max_tokens": 16 });
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

#[tokio::test]
async fn provider_options_reach_the_provider_and_native_values_come_back() {
    let e = ready().await;
    let (origin, rec) = openai_server().await;
    let res = openai_resource(&e, &origin, &["reasoning_effort"]).await;
    let effort = json!({ "provider_options": { "openai_compatible": { "reasoning_effort": "low" } } });
    let (s, events, _) = e.generate_body(&res, body(effort)).await;
    assert_eq!(s, StatusCode::OK);
    let usage = &events.iter().find(|(n, _)| n == "usage").unwrap().1;
    assert_eq!(usage["state"], "settled", "{usage}");
    assert_eq!(
        usage["native"]["usage"],
        json!({ "completion_tokens_details.reasoning_tokens": 0, "prompt_tokens_details.cached_tokens": 0 })
    );
    let done = &events.last().unwrap();
    assert_eq!(done.0, "done", "{events:?}");
    assert_eq!(
        (
            done.1["finish_reason"].as_str(),
            done.1["native"]["finish_reason"].as_str()
        ),
        (Some("stop"), Some("stop"))
    );
    assert_eq!(rec.all()[0].body["reasoning_effort"], "low");
    let recorded: Option<String> = sqlx::query_scalar(
        "SELECT native_finish_reason FROM resource_requests WHERE resource_id = $1 AND operation = 'model.generate'",
    )
    .bind(&res)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(recorded.as_deref(), Some("stop"));

    let (s, v) = e.embed(&res, &["one"]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["usage"]["native"]["usage"]["prompt_tokens"].is_i64(), "{v}");

    // The matrix, for operators and (granted operations only) for apps.
    let (s, m) = e
        .call(
            "GET",
            &format!("/api/v1/admin/resources/{res}/capabilities"),
            &[],
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{m}");
    let gen_opts = &m["capabilities"]["model.generate"]["options"]["provider_options"];
    assert!(
        gen_opts["openai_compatible"]["reasoning_effort"]["enum"].is_array(),
        "{m}"
    );
    assert!(m["available_provider_options"]["reasoning_effort"].is_object());
    assert_eq!(m["capabilities"]["model.embed"]["dimensions"], 8);
    let (_, app) = e.call("GET", "/_mw/api/v1/app", &[], Value::Null).await;
    let entry = app["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == res.as_str())
        .unwrap();
    assert_eq!(
        entry["capabilities"]["model.generate"]["options"]["provider_options"],
        *gen_opts
    );
}

#[tokio::test]
async fn options_outside_the_matrix_are_refused_with_the_field() {
    let e = ready().await;
    let (origin, rec) = openai_server().await;
    let res = openai_resource(&e, &origin, &[]).await;
    let cases = [
        (json!({ "temperature": 0.2 }), "/temperature"),
        (
            json!({ "provider_options": { "openai_compatible": { "reasoning_effort": "low" } } }),
            "/provider_options/openai_compatible/reasoning_effort",
        ),
        (
            json!({ "provider_options": { "anthropic": { "thinking": { "type": "adaptive" } } } }),
            "/provider_options/anthropic",
        ),
        (
            json!({ "provider_options": { "cohere": {} } }),
            "/provider_options/cohere",
        ),
        (
            json!({ "provider_options": { "openai_compatible": { "seed": 1 } } }),
            "/provider_options/openai_compatible/seed",
        ),
    ];
    for (extra, field) in cases {
        let path = format!("/_mw/api/v1/models/{res}/generate");
        let (s, v) = e
            .call("POST", &path, &[("idempotency-key", &key())], body(extra))
            .await;
        assert_eq!(
            (s, err(&v)),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                ("unsupported_option", field, true)
            ),
            "{v}"
        );
    }
    let (s, v) = e
        .embed_body(&res, json!({ "inputs": ["x"], "dimensions": 16 }))
        .await;
    assert_eq!(
        (s, err(&v)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            ("unsupported_option", "/dimensions", true)
        ),
        "{v}"
    );
    let (s, v) = e
        .embed_body(&res, json!({ "inputs": ["x"], "dimensions": 8 }))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(rec.all().len(), 1, "no refused request reached the provider");

    // A flag the preset does not offer is refused when the revision is saved.
    let (s, v) = e
        .call("POST", &format!("/api/v1/admin/resources/{res}/revisions"), &[],
              json!({ "config": { "connection": rec_conn(&e, &res).await, "generate": { "model": "m", "provider_options": ["thinking"] },
                                   "pricing": { "input_micros_per_mtok": 1, "output_micros_per_mtok": 1 } } }))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
}

async fn rec_conn(e: &Env, res: &str) -> String {
    sqlx::query_scalar(
        "SELECT v.config->>'connection' FROM resources r JOIN resource_revisions v
           ON v.resource_id = r.id AND v.revision = r.current_revision WHERE r.id = $1",
    )
    .bind(res)
    .fetch_one(e.db())
    .await
    .unwrap()
}

#[tokio::test]
async fn each_refusal_class_says_what_to_fix() {
    let e = ready().await;
    let (origin, _) = openai_server().await;
    let res = openai_resource(&e, &origin, &[]).await;
    let path = format!("/_mw/api/v1/models/{res}/generate");

    // Validation: the field at fault.
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            json!({ "messages": [], "max_tokens": 16 }),
        )
        .await;
    assert_eq!(
        (s, err(&v)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            ("validation_failed", "/messages", true)
        ),
        "{v}"
    );
    let (_, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            body(json!({ "max_tokens": 0 })),
        )
        .await;
    assert_eq!(err(&v), ("validation_failed", "/max_tokens", true), "{v}");
    let (_, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            json!({ "messages": [{ "role": "user", "content": "x" }] }),
        )
        .await;
    assert_eq!(
        err(&v),
        ("validation_failed", "/max_tokens", true),
        "missing field: {v}"
    );
    let (_, v) = e.call("POST", &path, &[], body(json!({}))).await;
    assert_eq!(
        err(&v),
        ("validation_failed", "", true),
        "a header has no pointer: {v}"
    );

    // Idempotency conflict: the same key with another body.
    let k = key();
    let (s, _) = e
        .call("POST", &path, &[("idempotency-key", &k)], body(json!({})))
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &k)],
            body(json!({ "max_tokens": 8 })),
        )
        .await;
    assert_eq!(
        (s, err(&v)),
        (StatusCode::CONFLICT, ("idempotency_conflict", "", true)),
        "{v}"
    );

    // Allowance: which limit.
    e.budget(1, None, 50).await;
    let (s, v) = e
        .call("POST", &path, &[("idempotency-key", &key())], body(json!({})))
        .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert!(v["error"]["fix"].as_str().unwrap().contains("token_limit"), "{v}");
    e.budget(1_000_000, Some(1_000_000_000), 50).await;

    // Forbidden: which grant is missing, without revealing anything to an app with no grant.
    sqlx::query("DELETE FROM user_resource_grants WHERE resource_id = $1 AND operation = 'model.generate'")
        .bind(&res)
        .execute(e.db())
        .await
        .unwrap();
    let (s, v) = e
        .call("POST", &path, &[("idempotency-key", &key())], body(json!({})))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(
        fix.contains("user grant") && fix.contains("model.generate"),
        "{fix}"
    );
    let other = format!("/_mw/api/v1/models/{}/generate", unique("nope"));
    let (s, v) = e
        .call("POST", &other, &[("idempotency-key", &key())], body(json!({})))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(
        v["error"].get("fix").is_none(),
        "unknown resources stay opaque: {v}"
    );
    sqlx::query("DELETE FROM app_resource_grants WHERE resource_id = $1 AND operation = 'model.embed'")
        .bind(&res)
        .execute(e.db())
        .await
        .unwrap();
    let (_, v) = e.embed(&res, &["x"]).await;
    assert!(v["error"]["fix"].as_str().unwrap().contains("app grant"), "{v}");
}
