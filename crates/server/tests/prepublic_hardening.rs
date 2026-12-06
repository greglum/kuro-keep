//! Pre-public hardening regression tests:
//! 1. `PATCH` nullable field clearing (`hit_limit: null` on guardrails, `default_model: null` on threads).
//! 2. `/v1/chat/completions` denies prompt probes with `403` before prompt lookup when app access is missing.

mod gp_support;

use axum::http::{Method, StatusCode};
use gp_support::setup;
use serde_json::json;

#[test]
fn check_config_rejects_retired_production_environment() {
    let config = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../deploy/middleware.example.toml"
    );
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_kurokeep"))
        .args(["check-config", "--config", config])
        .env("KUROGATE_ENV", "production")
        .output()
        .expect("start kurokeep");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("KUROGATE_ENV has been removed; use KUROKEEP_ENV.")
    );
}

#[tokio::test]
async fn prepublic_null_clears_hit_limit_and_default_model() {
    let h = setup().await;
    let tag = &h.app_id[6..];
    let guardrail_id = format!("clear-limit-{tag}");

    // 1. Guardrail PATCH with hit_limit omitted preserves hit_limit; explicit null clears it.
    let (cs, _) = h
        .admin(
            Method::POST,
            "/api/v1/admin/guardrails",
            json!({
                "id": guardrail_id, "display_name": "Before", "app_id": h.app_id,
                "stage": "input", "action": "redact", "priority": 10,
                "rules": [{ "kind": "pii", "kinds": ["ssn"] }],
                "hit_limit": { "max_hits": 2, "window_minutes": 60, "lock_minutes": 30 }
            }),
        )
        .await;
    assert_eq!(cs, StatusCode::CREATED);

    let (ps1, pv1) = h
        .admin(
            Method::PATCH,
            &format!("/api/v1/admin/guardrails/{guardrail_id}"),
            json!({ "display_name": "After Keep" }),
        )
        .await;
    assert_eq!(ps1, StatusCode::OK, "keep patch: {pv1}");
    assert_eq!(pv1["hit_limit"]["max_hits"], 2);

    let (ps2, pv2) = h
        .admin(
            Method::PATCH,
            &format!("/api/v1/admin/guardrails/{guardrail_id}"),
            json!({ "hit_limit": null }),
        )
        .await;
    assert_eq!(ps2, StatusCode::OK, "clear patch: {pv2}");
    assert!(pv2["hit_limit"].is_null(), "hit_limit must be null: {pv2}");

    // 2. Thread PATCH with default_model omitted preserves model; explicit null clears it.
    let (as1, _) = h
        .admin(
            Method::PATCH,
            &format!("/api/v1/admin/apps/{}", h.app_id),
            json!({ "store_threads": true }),
        )
        .await;
    assert_eq!(as1, StatusCode::OK);

    let (ts, tv) = h
        .app_api(
            Method::POST,
            "/_mw/api/v1/threads",
            json!({ "title": "Thread One", "default_model": h.model_id }),
        )
        .await;
    assert_eq!(ts, StatusCode::CREATED, "create thread: {tv}");
    let tid = tv["id"].as_str().expect("thread id").to_owned();
    assert_eq!(tv["default_model"], h.model_id);

    let (tps1, tpv1) = h
        .app_api(
            Method::PATCH,
            &format!("/_mw/api/v1/threads/{tid}"),
            json!({ "title": "Thread Kept" }),
        )
        .await;
    assert_eq!(tps1, StatusCode::OK, "keep thread patch: {tpv1}");
    assert_eq!(tpv1["default_model"], h.model_id);

    let (tps2, tpv2) = h
        .app_api(
            Method::PATCH,
            &format!("/_mw/api/v1/threads/{tid}"),
            json!({ "default_model": null }),
        )
        .await;
    assert_eq!(tps2, StatusCode::OK, "clear thread patch: {tpv2}");
    assert!(
        tpv2["default_model"].is_null(),
        "default_model must be null: {tpv2}"
    );
}

#[tokio::test]
async fn prepublic_chat_denies_prompt_probe_without_app_access() {
    let h = setup().await;
    let tag = &h.app_id[6..];
    let prompt_id = format!("secret-prompt-{tag}");
    let (ps, pv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/prompts",
            json!({
                "id": prompt_id, "display_name": "Secret", "app_id": h.app_id,
                "system_template": "Role", "user_template": "Ask {{ topic }}",
                "default_model": h.model_id,
                "variables": [{ "name": "topic", "required": true }]
            }),
        )
        .await;
    assert_eq!(ps, StatusCode::CREATED, "create prompt: {pv}");

    sqlx::query("DELETE FROM user_app_access WHERE principal_id = $1 AND app_id = $2")
        .bind(h.user_id)
        .bind(&h.app_id)
        .execute(&h.db)
        .await
        .expect("revoke app access");

    let auth = format!("Bearer {}", h.token);
    for (label, path, hdrs, body) in [
        (
            "chat existing kurokeep.prompt_id missing required var",
            "/v1/chat/completions",
            vec![("authorization", auth.as_str())],
            json!({ "kurokeep": { "prompt_id": prompt_id, "variables": {} } }),
        ),
        (
            "chat missing kurokeep.prompt_id",
            "/v1/chat/completions",
            vec![("authorization", auth.as_str())],
            json!({ "kurokeep": { "prompt_id": "no-such-prompt", "variables": {} } }),
        ),
        (
            "chat existing x-kurokeep-prompt header",
            "/v1/chat/completions",
            vec![
                ("authorization", auth.as_str()),
                ("x-kurokeep-prompt", prompt_id.as_str()),
            ],
            json!({ "messages": [{ "role": "user", "content": "hi" }] }),
        ),
        (
            "messages existing kurokeep.prompt_id body",
            "/v1/messages",
            vec![
                ("x-api-key", h.token.as_str()),
                ("anthropic-version", "2023-06-01"),
            ],
            json!({
                "kurokeep": { "prompt_id": prompt_id, "variables": {} },
                "max_tokens": 16,
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "messages existing x-kurokeep-prompt header",
            "/v1/messages",
            vec![
                ("x-api-key", h.token.as_str()),
                ("anthropic-version", "2023-06-01"),
                ("x-kurokeep-prompt", prompt_id.as_str()),
            ],
            json!({
                "max_tokens": 16,
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "responses existing kurokeep.prompt_id body",
            "/v1/responses",
            vec![("authorization", auth.as_str())],
            json!({
                "kurokeep": { "prompt_id": prompt_id, "variables": {} },
                "input": "hi"
            }),
        ),
        (
            "responses existing x-kurokeep-prompt header",
            "/v1/responses",
            vec![
                ("authorization", auth.as_str()),
                ("x-kurokeep-prompt", prompt_id.as_str()),
            ],
            json!({ "input": "hi" }),
        ),
    ] {
        let (s, b) = h
            .send(h.req(Method::POST, &h.app_host, path, &hdrs, Some(body)))
            .await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "{label} must fail 403 before prompt lookup: {}",
            String::from_utf8_lossy(&b)
        );
    }
}
