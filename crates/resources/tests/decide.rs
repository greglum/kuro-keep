#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! `model.decide` through the app route against the protocol fixtures: label, score and JSON
//! contracts, native structured output where the preset allows it and the prompt alone where it
//! does not, an answer that fails the contract (settled, `422 decision_invalid`, no model text),
//! and the two grants.

mod common;

use axum::http::StatusCode;
use common::{
    Env,
    connections::{openai_server, vendor_server},
    env, key, unique,
};
use serde_json::{Value, json};

async fn ready() -> Env {
    let e = env(|l| {
        l.model_timeout_secs = 2;
        l.request_timeout_secs = 10;
    })
    .await;
    e.budget(1_000_000, Some(1_000_000_000), 50).await;
    e
}

fn decide_model(output: Value) -> Value {
    json!({
        "decide": { "model": "fixture-chat", "output": output },
        "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 },
    })
}

/// An OpenAI-compatible connection on the fixture; `preset` decides native structured output.
fn openai(origin: &str, preset: Option<&str>) -> Value {
    let mut c = json!({ "id": unique("c-"), "display_name": "conn", "protocol": "openai_compatible",
                        "base_url": format!("{origin}/v1"), "allow_private_network": true });
    if let Some(p) = preset {
        c["preset"] = json!(p);
    }
    c
}

/// A model resource with a decide contract on `connection`, granted `model.decide`.
async fn resource(e: &Env, connection: Value, output: Value) -> String {
    let (s, v) = e.create_connection(connection.clone()).await;
    assert_eq!(s, StatusCode::OK, "connection: {v}");
    let res = unique("dec");
    let mut cfg = decide_model(output);
    cfg["connection"] = connection["id"].clone();
    e.create_resource(&res, "model", cfg).await;
    e.grant(&res, "model.decide").await;
    res
}

async fn decide(e: &Env, res: &str, body: Value) -> (StatusCode, Value) {
    let path = format!("/_mw/api/v1/models/{res}/decide");
    e.call("POST", &path, &[("idempotency-key", &key())], body).await
}

#[tokio::test]
async fn label_score_and_json_decisions_settle_with_native_structured_output() {
    let e = ready().await;
    let (origin, rec) = openai_server().await;
    let label = resource(
        &e,
        openai(&origin, Some("vllm")),
        json!({ "kind": "label", "labels": ["spam", "ham"] }),
    )
    .await;
    let (s, v) = decide(&e, &label, json!({ "input": r#"[[reply]]{"result":"spam"}"# })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["result"], "spam");
    assert_eq!(v["usage"]["state"], "settled", "{v}");
    assert!(v["usage"]["cost_micros"].as_i64().is_some_and(|c| c > 0), "{v}");
    let id: uuid::Uuid = v["request_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(e.op_state(id).await.unwrap().0, "settled");

    let chat = &rec.all()[0];
    assert_eq!(chat.body["messages"][0]["role"], "system");
    assert_eq!(chat.body["messages"][1]["role"], "user");
    assert_eq!(chat.body["max_tokens"], 512, "the default decide output cap");
    let format = &chat.body["response_format"];
    assert_eq!(format["type"], "json_schema");
    assert_eq!(format["json_schema"]["name"], "decision");
    assert_eq!(format["json_schema"]["strict"], true);
    assert_eq!(
        format["json_schema"]["schema"]["properties"]["result"],
        json!({ "type": "string", "enum": ["spam", "ham"] })
    );

    let score = resource(&e, openai(&origin, Some("vllm")), json!({ "kind": "score" })).await;
    let (s, v) = decide(&e, &score, json!({ "input": r#"[[reply]]{"result":0.75}"# })).await;
    assert_eq!((s, &v["result"]), (StatusCode::OK, &json!(0.75)), "{v}");

    let schema = json!({ "type": "object", "properties": { "name": { "type": "string", "maxLength": 10 },
                         "age": { "type": "integer" } }, "required": ["name"], "additionalProperties": false });
    let extract = resource(
        &e,
        openai(&origin, Some("vllm")),
        json!({ "kind": "json", "schema": schema }),
    )
    .await;
    let body = json!({ "context": "a sign-up form", "input": r#"[[reply]]{"result":{"name":"Ann"}}"# });
    let (s, v) = decide(&e, &extract, body).await;
    assert_eq!(
        (s, &v["result"]),
        (StatusCode::OK, &json!({ "name": "Ann" })),
        "{v}"
    );
    let chat = rec.all().pop().unwrap();
    let user = chat.body["messages"][1]["content"].as_str().unwrap();
    assert!(user.starts_with("Context:\na sign-up form\n\nInput:\n"), "{user}");
    let sent = &chat.body["response_format"]["json_schema"];
    assert_eq!(
        sent["strict"], false,
        "an optional property is not strict-eligible"
    );
    assert_eq!(
        sent["schema"]["properties"]["result"]["properties"]["name"],
        json!({ "type": "string" }),
        "maxLength is enforced here, not sent"
    );

    // Apps see the output kind and labels, never the operator's schema.
    let (s, v) = e.call("GET", "/_mw/api/v1/app", &[], Value::Null).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let output = |id: &str| {
        let r = v["resources"].as_array().unwrap().iter().find(|r| r["id"] == id);
        r.map(|r| r["decide_output"].clone()).unwrap_or_default()
    };
    assert_eq!(
        output(&label),
        json!({ "kind": "label", "labels": ["spam", "ham"] })
    );
    assert_eq!(output(&score), json!({ "kind": "score" }));
    assert_eq!(output(&extract), json!({ "kind": "json" }));
}

#[tokio::test]
async fn an_answer_outside_the_contract_is_settled_and_refused_without_its_text() {
    let e = ready().await;
    let (origin, rec) = openai_server().await;
    // No preset: no native structured output, the prompt alone carries the contract.
    let res = resource(
        &e,
        openai(&origin, None),
        json!({ "kind": "label", "labels": ["spam", "ham"] }),
    )
    .await;
    let (s, v) = decide(&e, &res, json!({ "input": r#"[[reply]]{"result":"eggs"}"# })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "decision_invalid");
    assert!(v["error"]["fix"].is_string(), "agent-actionable: {v}");
    assert!(
        !v.to_string().contains("eggs"),
        "the model's text is never echoed: {v}"
    );
    let id: uuid::Uuid = v["error"]["request_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(e.op_state(id).await.unwrap().0, "settled", "the provider charged");
    let outcome: String = sqlx::query_scalar("SELECT outcome FROM resource_requests WHERE id = $1")
        .bind(id)
        .fetch_one(e.db())
        .await
        .unwrap();
    assert_eq!(outcome, "decision_invalid");
    let chat = &rec.all()[0];
    assert!(chat.body.get("response_format").is_none(), "{}", chat.body);
    let system = chat.body["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains(r#"{"result": ...}"#) && system.contains("spam"),
        "{system}"
    );

    // Not JSON at all, and a provider failure after sending (unresolved, not a decision error).
    let (s, v) = decide(&e, &res, json!({ "input": "plain words" })).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("decision_invalid"))
    );
    let (s, v) = decide(&e, &res, json!({ "input": "[[status-500]] x" })).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("upstream_failed"))
    );
    let id: uuid::Uuid = v["error"]["request_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(e.op_state(id).await.unwrap().0, "unresolved");
}

#[tokio::test]
async fn gemini_decisions_use_a_json_response_schema() {
    let e = ready().await;
    let (origin, rec) = vendor_server().await;
    let key = e.secret_value(&unique("gemini-key"), "gemini-test-key");
    let conn = json!({ "id": unique("gm-"), "display_name": "Gemini", "protocol": "gemini", "preset": "gemini_api",
                       "base_url": format!("{origin}/v1beta"), "auth": { "kind": "api_key_header", "secret": key },
                       "allow_private_network": true });
    let schema = json!({ "type": "object", "properties": { "name": { "type": "string", "maxLength": 3 } },
                         "required": ["name"], "additionalProperties": false });
    let res = resource(&e, conn, json!({ "kind": "json", "schema": schema })).await;
    let (s, v) = decide(
        &e,
        &res,
        json!({ "input": r#"[[reply]]{"result":{"name":"Ann"}}"# }),
    )
    .await;
    assert_eq!(
        (s, &v["result"]),
        (StatusCode::OK, &json!({ "name": "Ann" })),
        "{v}"
    );
    assert_eq!(v["usage"]["state"], "settled");
    // maxLength is enforced by the middleware even though Gemini is not sent it.
    let (s, v) = decide(
        &e,
        &res,
        json!({ "input": r#"[[reply]]{"result":{"name":"Annabel"}}"# }),
    )
    .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("decision_invalid"))
    );

    let call = &rec.all()[0];
    assert!(
        call.path.ends_with("/models/fixture-chat:streamGenerateContent"),
        "{}",
        call.path
    );
    let config = &call.body["generationConfig"];
    assert_eq!(config["responseMimeType"], "application/json");
    assert_eq!(
        config["responseJsonSchema"]["properties"]["result"]["properties"]["name"],
        json!({ "type": "string" })
    );
    assert!(
        call.body["systemInstruction"]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("maxLength")
    );
}

#[tokio::test]
async fn decisions_need_both_grants_and_a_valid_contract() {
    let e = ready().await;
    let (origin, _) = openai_server().await;
    let conn = openai(&origin, Some("vllm"));
    let (s, v) = e.create_connection(conn.clone()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    for bad in [
        json!({ "kind": "label", "labels": [] }),
        json!({ "kind": "label", "labels": ["a", "a"] }),
        json!({ "kind": "json", "schema": { "type": "string", "format": "email" } }),
    ] {
        let mut cfg = decide_model(bad.clone());
        cfg["connection"] = conn["id"].clone();
        let body = json!({ "id": unique("bad"), "kind": "model", "display_name": "bad", "config": cfg });
        let (s, _) = e.call("POST", "/api/v1/admin/resources", &[], body).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }

    let res = unique("dec");
    let mut cfg = decide_model(json!({ "kind": "score" }));
    cfg["connection"] = conn["id"].clone();
    e.create_resource(&res, "model", cfg).await;
    let input = json!({ "input": r#"[[reply]]{"result":1}"# });
    // `model.generate` grants do not cover decisions.
    e.grant(&res, "model.generate").await;
    let (s, v) = decide(&e, &res, input.clone()).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("forbidden"))
    );
    sqlx::query(
        "INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1, $2, 'model.decide')",
    )
    .bind(&e.app)
    .bind(&res)
    .execute(e.db())
    .await
    .unwrap();
    let (s, _) = decide(&e, &res, input.clone()).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "the app grant alone is not enough");
    sqlx::query("INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.decide')")
        .bind(e.user)
        .bind(&res)
        .execute(e.db())
        .await
        .unwrap();
    let (s, v) = decide(&e, &res, input).await;
    assert_eq!((s, &v["result"]), (StatusCode::OK, &json!(1)), "{v}");
}
