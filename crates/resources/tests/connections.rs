#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Connection registry: validation, presets, redaction, audit, and model resources that name
//! a connection.

mod common;

use axum::http::StatusCode;
use common::{env, env_config, key, unique};
use serde_json::{Value, json};

fn code(v: &Value) -> Option<&str> {
    v["error"]["code"].as_str()
}

#[tokio::test]
async fn connections_validate_redact_and_audit() {
    let e = env(|_| {}).await;
    let secret = e.secret_value("openai-key", "sk-test-not-a-real-key");
    let id = unique("oa-");
    let (s, v) = e
        .create_connection(json!({
            "id": id, "display_name": "OpenAI", "protocol": "openai_compatible", "preset": "openai",
            "auth": { "kind": "bearer", "secret": secret },
        }))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["base_url"], "https://api.openai.com/v1", "preset default");
    assert_eq!(v["auth"]["secret"], json!({ "ref": secret, "set": true }));
    assert!(!v.to_string().contains("sk-test-not-a-real-key"));

    let (s, v) = e
        .create_connection(json!({
            "id": id, "display_name": "again", "protocol": "openai_compatible", "preset": "openai",
            "auth": { "kind": "bearer", "secret": secret },
        }))
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    // The console shows a taken id inline on the ID field, not as "reload and try again".
    assert_eq!(v["error"]["field"], "/id", "{v}");
    assert_eq!(
        v["error"]["message"],
        format!("A connection with ID {id} already exists.")
    );

    let refused = [
        // https unless private networks are allowed
        json!({ "protocol": "openai_compatible", "base_url": "http://llm.example.com/v1" }),
        // metadata service, even with the flag
        json!({ "protocol": "openai_compatible", "base_url": "http://169.254.169.254/v1", "allow_private_network": true }),
        json!({ "protocol": "openai_compatible", "base_url": "https://10.0.0.5/v1" }),
        // a credential needs https, even on a private network (loopback IP literals excepted)
        json!({ "protocol": "openai_compatible", "base_url": "http://10.0.0.5/v1", "allow_private_network": true,
                "auth": { "kind": "bearer", "secret": secret } }),
        // bearer without a secret
        json!({ "protocol": "openai_compatible", "base_url": "https://llm.example.com/v1", "auth": { "kind": "bearer" } }),
        // openai preset needs bearer
        json!({ "protocol": "openai_compatible", "preset": "openai" }),
        // presets belong to openai_compatible; bedrock takes a region only
        json!({ "protocol": "bedrock", "preset": "vllm", "region": "us-west-2" }),
        json!({ "protocol": "bedrock", "region": "us-west-2", "base_url": "https://x.example.com" }),
        json!({ "protocol": "openai_compatible", "base_url": "https://llm.example.com/v1", "auth": { "kind": "api_key_header", "secret": secret, "header": "host" } }),
        json!({ "protocol": "smtp", "base_url": "https://llm.example.com/v1" }),
        // the fixture is an inline test provider, never a connection
        json!({ "protocol": "http_fixture", "base_url": "http://127.0.0.1:9/", "allow_private_network": true }),
    ];
    for mut body in refused {
        body["id"] = json!(unique("bad-"));
        body["display_name"] = json!("bad");
        let (s, v) = e.create_connection(body.clone()).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {v}");
    }

    // Patch: fields merge and re-validate; protocol is fixed.
    let path = format!("/api/v1/admin/connections/{id}");
    let (s, v) = e
        .call(
            "PATCH",
            &path,
            &[],
            json!({ "enabled": false, "display_name": "Off" }),
        )
        .await;
    assert_eq!((s, v["enabled"].as_bool()), (StatusCode::OK, Some(false)), "{v}");
    let (s, _) = e
        .call(
            "PATCH",
            &path,
            &[],
            json!({ "base_url": "http://api.openai.com/v1" }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = e
        .call("PATCH", &path, &[], json!({ "protocol": "bedrock" }))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = e
        .call(
            "PATCH",
            "/api/v1/admin/connections/missing-one",
            &[],
            json!({ "enabled": true }),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // The shared test database keeps connections from earlier runs, so follow the pages.
    let mut page = "/api/v1/admin/connections?limit=200".to_owned();
    let item = loop {
        let (s, v) = e.call("GET", &page, &[], Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        assert!(!v.to_string().contains("sk-test-not-a-real-key"));
        let found = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id.as_str())
            .cloned();
        match (found, v["cursor"].as_str()) {
            (Some(item), _) => break item,
            (None, Some(next)) => page = format!("/api/v1/admin/connections?limit=200&cursor={next}"),
            (None, None) => panic!("connection {id} not listed"),
        }
    };
    assert_eq!(item["display_name"], "Off");
    assert_eq!(item["auth"]["secret"]["set"], true);

    let audit: Vec<(String, String, Value)> =
        sqlx::query_as("SELECT action, outcome, detail FROM audit_events WHERE target_kind = 'connection' AND target_id = $1 ORDER BY id")
            .bind(&id)
            .fetch_all(e.db())
            .await
            .unwrap();
    let actions: Vec<(&str, &str)> = audit.iter().map(|(a, o, _)| (a.as_str(), o.as_str())).collect();
    assert_eq!(
        actions,
        [
            ("connection.create", "success"),
            ("connection.create", "refused"),
            ("connection.update", "success"),
            ("connection.update", "refused"),
        ]
    );
    for (_, _, detail) in &audit {
        assert!(
            !detail.to_string().contains("file:"),
            "audit carries no auth: {detail}"
        );
    }

    // A row saved under older rules (plain http with a credential) can still be renamed or
    // disabled; a patch that touches the endpoint is checked again.
    sqlx::query("UPDATE connections SET base_url = 'http://api.openai.com/v1' WHERE id = $1")
        .bind(&id)
        .execute(e.db())
        .await
        .unwrap();
    let (s, v) = e
        .call(
            "PATCH",
            &path,
            &[],
            json!({ "display_name": "Legacy", "enabled": false }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "rename a legacy row: {v}");
    let (s, _) = e
        .call("PATCH", &path, &[], json!({ "allow_private_network": false }))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn model_resources_name_a_connection_that_serves_their_capabilities() {
    let e = env(|_| {}).await;
    let tei = unique("tei-");
    let (s, v) = e
        .create_connection(json!({
            "id": tei, "display_name": "TEI", "protocol": "openai_compatible", "preset": "hf_tei",
            "base_url": "https://tei.example.com/v1",
        }))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // Private but keyed: the key means the provider can charge, so pricing is still required.
    let keyed = unique("keyed-");
    let (s, v) = e
        .create_connection(json!({
            "id": keyed, "display_name": "Keyed LAN", "protocol": "openai_compatible", "preset": "vllm",
            "base_url": "http://127.0.0.1:9/v1", "allow_private_network": true,
            "auth": { "kind": "bearer", "secret": "env:MW_CONN_NOT_PROVISIONED" },
        }))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let embed = json!({ "model": "bge", "version": "1", "dimensions": 8 });
    let pricing = json!({ "input_micros_per_mtok": 1, "output_micros_per_mtok": 1 });
    let cases = [
        (
            json!({ "connection": tei, "generate": { "model": "x" } }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "connection": "no-such-connection", "embed": embed }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "connection": tei, "endpoint": "https://x.example.com", "embed": embed }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "connection": tei, "provider": "http_fixture", "embed": embed }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // The inline fixture passes egress as a private network: metadata is still refused.
        (
            json!({ "provider": "http_fixture", "endpoint": "http://169.254.169.254/", "embed": embed }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // A public connection may reach a paid provider, so its resources need pricing.
        (
            json!({ "connection": tei, "embed": embed }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "connection": tei, "embed": embed, "pricing": pricing }),
            StatusCode::OK,
        ),
        (
            json!({ "connection": keyed, "embed": embed }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ];
    for (config, want) in cases {
        let body = json!({ "id": unique("res"), "kind": "model", "display_name": "m", "config": config });
        let (s, v) = e.call("POST", "/api/v1/admin/resources", &[], body).await;
        assert_eq!(s, want, "{config}: {v}");
        if want == StatusCode::OK {
            assert_eq!(v["config"]["connection"], tei.as_str());
            assert!(v["config"].get("provider").is_none(), "{v}");
        } else {
            assert_eq!(code(&v), Some("validation_failed"), "{v}");
        }
    }
}

#[tokio::test]
async fn connection_secrets_stay_inside_their_scope() {
    let e = env(|_| {}).await;
    let outside = e.dir.with_extension("outside");
    std::fs::write(&outside, "host-secret").unwrap();
    let link = e.dir.join("escape");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let sub = e.dir.join("a-directory");
    std::fs::create_dir_all(&sub).unwrap();
    let big = e.dir.join("oversized");
    std::fs::write(&big, "k".repeat(16 * 1024 + 1)).unwrap();
    let file = |p: &std::path::Path| format!("file:{}", p.display());
    let conn = |secret: &str| {
        json!({ "id": unique("sc-"), "display_name": "scoped", "protocol": "openai_compatible",
                "base_url": "https://llm.example.com/v1", "auth": { "kind": "bearer", "secret": secret } })
    };
    let refused = [
        ("env:DATABASE_URL".to_owned(), "env:MW_CONN_"),
        (file(&outside), "env:MW_CONN_"),
        // Never followed, so where it points is not revealed: refused as a symlink.
        (file(&link), "no symlink"),
        (file(&sub), "regular files"),
        (file(&big), "regular files"),
    ];
    for (secret, rule) in &refused {
        let (s, v) = e.create_connection(conn(secret)).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{secret}: {v}");
        let text = v.to_string();
        assert!(text.contains(rule), "the error names the rule: {text}");
        assert!(
            !text.contains(secret.as_str()),
            "the error never names the reference: {text}"
        );
    }

    // In scope but not provisioned yet: accepted, shown as unset.
    let body = conn("env:MW_CONN_NOT_PROVISIONED");
    let id = body["id"].as_str().unwrap().to_owned();
    let (s, v) = e.create_connection(body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["auth"]["secret"]["set"], false);

    let path = format!("/api/v1/admin/connections/{id}");
    for (secret, _) in &refused {
        let auth = json!({ "auth": { "kind": "bearer", "secret": secret } });
        let (s, v) = e.call("PATCH", &path, &[], auth).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{secret}: {v}");
    }
    let _ = std::fs::remove_file(&outside);
}

#[tokio::test]
async fn patches_clear_nullable_fields_audit_the_endpoint_and_keep_paid_models_priced() {
    let e = env(|_| {}).await;
    let id = unique("lan-");
    let (s, v) = e
        .create_connection(json!({
            "id": id, "display_name": "LAN", "protocol": "openai_compatible", "preset": "vllm",
            "base_url": "http://127.0.0.1:9/v1", "api_version": "2024-10-21",
            "allow_private_network": true,
        }))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // A private, keyless connection on a private address may serve unpriced resources.
    let res = unique("res");
    let config = json!({ "connection": id, "generate": { "model": "m" } });
    let body = json!({ "id": res, "kind": "model", "display_name": "m", "config": config });
    let (s, v) = e.call("POST", "/api/v1/admin/resources", &[], body).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    let path = format!("/api/v1/admin/connections/{id}");
    let (s, v) = e.call("PATCH", &path, &[], json!({})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "an empty patch: {v}");
    let (s, v) = e
        .call(
            "PATCH",
            &path,
            &[],
            json!({ "allow_private_network": false, "base_url": "https://llm.example.com/v1" }),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "going public with an unpriced model: {v}"
    );
    assert!(v.to_string().contains("pricing"), "{v}");
    let auth = json!({ "auth": { "kind": "bearer", "secret": "env:MW_CONN_NOT_PROVISIONED" } });
    let (s, v) = e.call("PATCH", &path, &[], auth).await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "adding a key with an unpriced model: {v}"
    );
    assert!(v.to_string().contains("pricing"), "{v}");

    let (s, v) = e
        .call(
            "PATCH",
            &path,
            &[],
            json!({ "api_version": null, "base_url": "http://127.0.0.2:9/v1" }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["api_version"], Value::Null, "null clears");
    let detail: Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE target_id = $1 AND action = 'connection.update' AND outcome = 'success'",
    )
    .bind(&id)
    .fetch_one(e.db())
    .await
    .unwrap();
    assert_eq!(
        detail["base_url"],
        json!({ "old": "http://127.0.0.1:9/v1", "new": "http://127.0.0.2:9/v1" })
    );
    assert_eq!(detail["fields"], json!(["base_url", "api_version"]));
}

/// The inline fixture provider runs only with `dev_fixture_providers`: refused on save, and a
/// row written past the API is refused at admission before anything is reserved or sent.
#[tokio::test]
async fn the_fixture_provider_needs_the_dev_flag() {
    let e = env_config(|c| c.dev_fixture_providers = false).await;
    let res = unique("fx");
    let body = json!({ "id": res, "kind": "model", "display_name": "fx", "config": e.model_config(8) });
    let (s, v) = e.call("POST", "/api/v1/admin/resources", &[], body).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v.to_string().contains("dev_fixture_providers"), "{v}");

    sqlx::query("INSERT INTO resources (id, kind, display_name, enabled, current_revision) VALUES ($1, 'model', $1, true, 1)")
        .bind(&res)
        .execute(e.db())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO resource_revisions (resource_id, revision, config, capabilities, created_by)
         VALUES ($1, 1, $2, ARRAY['model.generate', 'model.embed'], $3)",
    )
    .bind(&res)
    .bind(e.model_config(8))
    .bind(e.operator)
    .execute(e.db())
    .await
    .unwrap();
    e.grant(&res, "model.embed").await;
    e.budget(1_000_000, None, 4).await;
    let path = format!("/_mw/api/v1/models/{res}/embed");
    let (s, v) = e
        .call(
            "POST",
            &path,
            &[("idempotency-key", &key())],
            json!({ "inputs": ["hi"] }),
        )
        .await;
    assert_eq!(
        (s, code(&v)),
        (StatusCode::SERVICE_UNAVAILABLE, Some("unavailable")),
        "{v}"
    );
    let reserved: i64 = sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE resource_id = $1")
        .bind(&res)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!(reserved, 0);
}
