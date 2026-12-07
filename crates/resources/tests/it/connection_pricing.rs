//! Pricing follows the address a connection actually reaches: an unpriced model resource needs
//! a private, keyless connection whose host is (or resolves only to) private addresses, on save
//! and again at admission. A zero price counts as none. Inline Bedrock resources always need
//! pricing; stored unpriced ones still load but cannot spend. No test here reaches a provider.

use crate::common::{Env, env, unique};
use axum::http::StatusCode;
use serde_json::{Value, json};

const PRICING: &str = "pricing";

fn keyless(base_url: &str) -> Value {
    json!({ "id": unique("pc-"), "display_name": "LAN", "protocol": "openai_compatible", "preset": "vllm",
            "base_url": base_url, "allow_private_network": true })
}

fn unpriced(connection: &Value) -> Value {
    json!({ "connection": connection["id"], "generate": { "model": "m" },
            "embed": { "model": "e", "version": "1", "dimensions": 8 } })
}

async fn create(e: &Env, config: Value) -> (StatusCode, Value) {
    let body = json!({ "id": unique("res"), "kind": "model", "display_name": "m", "config": config });
    e.call("POST", "/api/v1/admin/resources", &[], body).await
}

async fn ops(e: &Env, res: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM paid_operations WHERE resource_id = $1")
        .bind(res)
        .fetch_one(e.db())
        .await
        .unwrap()
}

/// An unpriced call is refused before anything is reserved, with text naming pricing.
async fn refused_unpriced(e: &Env, res: &str) {
    let (s, v) = e.embed(res, &["hello"]).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap_or("").contains(PRICING),
        "{v}"
    );
    let (s, _, _) = e.generate(res, "hello").await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(ops(e, res).await, 0, "nothing reserved");
}

#[tokio::test]
async fn the_exemption_needs_a_private_address_on_save() {
    let e = env(|_| {}).await;
    // A private flag on a public address is not exempt; a name that resolves to loopback is.
    for (base_url, want) in [
        ("http://8.8.8.8:1/v1", StatusCode::UNPROCESSABLE_ENTITY),
        (
            "http://mw-catalog-test.invalid/v1",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("http://localhost:9/v1", StatusCode::CREATED),
        ("http://10.0.0.9:9/v1", StatusCode::CREATED),
    ] {
        let conn = keyless(base_url);
        let (s, v) = e.create_connection(conn.clone()).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        let (s, v) = create(&e, unpriced(&conn)).await;
        assert_eq!(s, want, "{base_url}: {v}");
        if want != StatusCode::CREATED {
            assert!(v.to_string().contains("private addresses"), "{v}");
        }
    }

    // Moving an exempt connection to a public address is refused while it has unpriced users;
    // renaming or disabling it is not an address change.
    let conn = keyless("http://127.0.0.1:9/v1");
    let (s, _) = e.create_connection(conn.clone()).await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, v) = create(&e, unpriced(&conn)).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let path = format!("/api/v1/admin/connections/{}", conn["id"].as_str().unwrap());
    let (s, v) = e
        .call("PATCH", &path, &[], json!({ "base_url": "http://8.8.8.8:1/v1" }))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v.to_string().contains(PRICING), "{v}");
    let (s, v) = e
        .call(
            "PATCH",
            &path,
            &[],
            json!({ "display_name": "LAN 2", "enabled": false }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn admission_rechecks_the_address() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    let conn = keyless("http://127.0.0.1:9/v1");
    let res = e.connected_model(conn.clone(), unpriced(&conn)).await;
    // A row changed past the API (or a name that now resolves publicly) ends the exemption.
    sqlx::query("UPDATE connections SET base_url = 'http://8.8.8.8:1/v1' WHERE id = $1")
        .bind(conn["id"].as_str().unwrap())
        .execute(e.db())
        .await
        .unwrap();
    refused_unpriced(&e, &res).await;
}

#[tokio::test]
async fn admission_rechecks_https_for_a_credential() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    let mut conn = keyless("http://127.0.0.1:9/v1");
    let key = e.secret_value(&unique("pc-key"), "pc-test-key");
    conn["auth"] = json!({ "kind": "bearer", "secret": key });
    let mut cfg = unpriced(&conn);
    cfg["pricing"] = json!({ "input_micros_per_mtok": 1, "output_micros_per_mtok": 1 });
    let res = e.connected_model(conn.clone(), cfg).await;
    // A row changed past the API to send the key over plain http to a LAN host is refused.
    sqlx::query("UPDATE connections SET base_url = 'http://10.0.0.5/v1' WHERE id = $1")
        .bind(conn["id"].as_str().unwrap())
        .execute(e.db())
        .await
        .unwrap();
    let (s, v) = e.embed(&res, &["hello"]).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(ops(&e, &res).await, 0, "nothing reserved");
}

#[tokio::test]
async fn inline_bedrock_needs_pricing_and_stored_unpriced_revisions_cannot_spend() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    let embed = json!({ "model": "amazon.titan-embed-text-v2:0", "version": "2", "dimensions": 8 });
    let pricing = json!({ "input_micros_per_mtok": 1, "output_micros_per_mtok": 1 });
    let bare = json!({ "provider": "bedrock", "region": "us-west-2", "embed": embed });
    // A zero price is no price: it would hold and settle nothing against a cost limit.
    let mut free = bare.clone();
    free["pricing"] = json!({ "input_micros_per_mtok": 0, "output_micros_per_mtok": 0 });
    for config in [bare.clone(), free] {
        let (s, v) = create(&e, config).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert!(
            v.to_string().contains("bedrock model resource needs pricing"),
            "{v}"
        );
    }

    let mut priced = bare.clone();
    priced["pricing"] = pricing;
    let res = unique("res");
    e.create_resource(&res, "model", priced).await;
    let rev = json!({ "config": bare, "expected_revision": 1 });
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{res}/revisions"),
            &[],
            rev,
        )
        .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a revision is checked too: {v}"
    );

    // A revision stored before the rule: it still loads, but admission refuses to spend.
    sqlx::query(
        "INSERT INTO resource_revisions (resource_id, revision, config, capabilities, created_by)
         SELECT resource_id, 2, config - 'pricing', capabilities, created_by FROM resource_revisions
          WHERE resource_id = $1 AND revision = 1",
    )
    .bind(&res)
    .execute(e.db())
    .await
    .unwrap();
    sqlx::query("UPDATE resources SET current_revision = 2 WHERE id = $1")
        .bind(&res)
        .execute(e.db())
        .await
        .unwrap();
    e.grant(&res, "model.embed").await;
    let (s, v) = e.embed(&res, &["hello"]).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap_or("").contains(PRICING),
        "{v}"
    );
    assert_eq!(ops(&e, &res).await, 0);
}

#[tokio::test]
async fn paid_models_need_positive_cache_write_rates_when_set() {
    const CACHE_WRITE_ERROR: &str = "cache_write_micros_per_mtok must be above zero when set";
    let e = env(|_| {}).await;
    let bedrock = json!({ "id": unique("br-"), "display_name": "Bedrock", "protocol": "bedrock", "region": "us-west-2" });
    let private = keyless("http://127.0.0.1:9/v1");
    for conn in [&bedrock, &private] {
        let (s, v) = e.create_connection(conn.clone()).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
    }

    for (mut config, base_error) in [
        (
            json!({ "provider": "bedrock", "region": "us-west-2" }),
            "a bedrock model resource needs pricing above zero",
        ),
        (
            json!({ "connection": bedrock["id"] }),
            "a model resource needs pricing above zero",
        ),
    ] {
        config["generate"] = json!({ "model": "amazon.nova-micro-v1:0" });
        for (base_rate, cache_rate, error) in [
            (1, None, None),
            (1, Some(0), Some(CACHE_WRITE_ERROR)),
            (1, Some(2), None),
            (0, Some(0), Some(base_error)),
        ] {
            config[PRICING] = json!({
                "input_micros_per_mtok": base_rate,
                "output_micros_per_mtok": base_rate,
            });
            if let Some(rate) = cache_rate {
                config[PRICING]["cache_write_micros_per_mtok"] = json!(rate);
            }
            let (s, v) = create(&e, config.clone()).await;
            if let Some(error) = error {
                assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{config}: {v}");
                let message = v["error"]["message"].as_str().unwrap_or("");
                assert!(message.contains(error), "{config}: {v}");
                if base_rate == 0 {
                    assert!(!message.contains(CACHE_WRITE_ERROR), "{config}: {v}");
                }
            } else {
                assert_eq!(s, StatusCode::CREATED, "{config}: {v}");
            }
        }
    }

    let mut config = unpriced(&private);
    for base_rate in [0, 1] {
        config[PRICING] = json!({
            "input_micros_per_mtok": base_rate,
            "output_micros_per_mtok": base_rate,
            "cache_write_micros_per_mtok": 0,
        });
        let (s, v) = create(&e, config.clone()).await;
        assert_eq!(s, StatusCode::CREATED, "{config}: {v}");
    }

    // Ending a connection's pricing exemption must fail when any dependent model has
    // positive base pricing paired with zero cache_write_micros_per_mtok.
    let exempt = keyless("http://127.0.0.1:9/v1");
    let (s, _) = e.create_connection(exempt.clone()).await;
    assert_eq!(s, StatusCode::CREATED);
    let mut cfg = unpriced(&exempt);
    cfg[PRICING] = json!({
        "input_micros_per_mtok": 1,
        "output_micros_per_mtok": 1,
        "cache_write_micros_per_mtok": 0,
    });
    let res_id = unique("cw");
    let (s, v) = e
        .call(
            "POST",
            "/api/v1/admin/resources",
            &[],
            json!({ "id": res_id, "kind": "model", "display_name": "cw", "config": cfg }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    let patch_path = format!("/api/v1/admin/connections/{}", exempt["id"].as_str().unwrap());
    let (s, v) = e
        .call(
            "PATCH",
            &patch_path,
            &[],
            json!({ "base_url": "http://8.8.8.8:1/v1" }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let msg = v["error"]["message"].as_str().unwrap_or("");
    assert!(msg.contains(CACHE_WRITE_ERROR), "{v}");
    assert!(msg.contains(&res_id), "{v}");

    // Updating the model to omit cache_write_micros_per_mtok lets the connection edit succeed.
    cfg[PRICING] = json!({ "input_micros_per_mtok": 1, "output_micros_per_mtok": 1 });
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/v1/admin/resources/{res_id}/revisions"),
            &[],
            json!({ "config": cfg, "expected_revision": 1 }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, v) = e
        .call(
            "PATCH",
            &patch_path,
            &[],
            json!({ "base_url": "http://8.8.8.8:1/v1" }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn a_stored_bedrock_region_is_checked_at_admission() {
    let e = env(|_| {}).await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    let conn = json!({ "id": unique("br-"), "display_name": "Bedrock", "protocol": "bedrock", "region": "us-west-2" });
    let model = json!({ "generate": { "model": "amazon.nova-micro-v1:0" },
                        "pricing": { "input_micros_per_mtok": 1, "output_micros_per_mtok": 1 } });
    let res = e.connected_model(conn.clone(), model).await;
    sqlx::query("UPDATE connections SET region = 'us-west-2.evil.example' WHERE id = $1")
        .bind(conn["id"].as_str().unwrap())
        .execute(e.db())
        .await
        .unwrap();
    let (s, _, _) = e.generate(&res, "hello").await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        ops(&e, &res).await,
        0,
        "refused before reserving or building a client"
    );
}
