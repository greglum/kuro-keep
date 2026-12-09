//! Pre-public hardening regression tests:
//! 1. `PATCH` nullable field clearing (`hit_limit: null` on guardrails, `default_model: null` on threads).
//! 2. `/v1/chat/completions` denies prompt probes with `403` before prompt lookup when app access is missing.

use axum::http::{Method, StatusCode};
use serde_json::json;
use sqlx::{Connection, PgConnection, types::Uuid};

use crate::gp_support::setup;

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
async fn invalid_cli_command_or_args_exits_before_migrating_database() {
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let base = kernel::test_db::test_database_url("postgres://postgres:dev@127.0.0.1:55432/mw_prepublic");
    let tag = Uuid::new_v4().simple().to_string();
    let url = kernel::test_db::create_isolated_database(&base, &format!("mw_cli_parse_{tag}")).await;
    let dir = std::env::temp_dir().join(format!("kg-cli-parse-{tag}"));
    for sub in ["artifacts", "staging"] {
        std::fs::create_dir_all(dir.join(sub)).expect("temp dir");
    }
    let _dir_guard = TempDirGuard(dir.clone());

    let cfg_path = dir.join("middleware.toml");
    let cfg_toml = format!(
        r#"listen = "127.0.0.1:0"
database_url = "env:KUROKEEP_TEST_CLI_DB_URL"
artifacts_dir = "{dir}/artifacts"
staging_dir = "{dir}/staging"
console_dir = "{dir}"
connection_secrets_dir = "{dir}"
dev_insecure_cookies = true
[oidc]
issuer = "http://127.0.0.1:9"
client_id = "middleware-test"
[[origins]]
host = "console.localhost"
kind = "management"
public_url = "http://console.localhost"
"#,
        dir = dir.display()
    );
    std::fs::write(&cfg_path, cfg_toml).expect("write config");
    let cfg_str = cfg_path.to_str().expect("utf8 config path");

    let run_cli = |db_url: &str, args: &[&str]| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_kurokeep"));
        for k in ["KUROGATE_ENV", "KUROKEEP_ENV", "MW_ENV", "MIDDLEWARE_ENV"] {
            cmd.env_remove(k);
        }
        cmd.env("KUROKEEP_TEST_CLI_DB_URL", db_url)
            .args(args)
            .output()
            .expect("run kurokeep")
    };

    // 1. Rejected commands/flags/values must exit before opening any TCP connection to Postgres.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind db probe");
    probe.set_nonblocking(true).expect("nonblocking probe");
    let probe_addr = probe.local_addr().expect("probe addr");
    let probe_url = format!("postgres://postgres:dev@{probe_addr}/unused");

    let ok = run_cli(&probe_url, &["check-config", "--config", cfg_str]);
    assert!(
        ok.status.success(),
        "check-config with env secret should succeed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ok.stdout).contains("config ok"),
        "stdout: {}",
        String::from_utf8_lossy(&ok.stdout)
    );

    for (args, expected_err) in [
        (
            vec!["release-unknown", "--config", cfg_str, "demo"],
            "unknown command or arguments: release-unknown",
        ),
        (
            vec!["release-status", "--config", cfg_str, "--bogus"],
            "unknown option: --bogus",
        ),
        (
            vec!["app-ensure", "--config", cfg_str, "demo", "Demo", "private"],
            "asset_visibility must be public or protected",
        ),
        (
            vec![
                "mint-operator-token",
                "--config",
                cfg_str,
                "http://127.0.0.1:9",
                "op-1",
                "tok",
                "--ttl-hours",
                "0",
            ],
            "ttl_hours must be between 1 and 720",
        ),
        (
            vec![
                "release-activate",
                "--config",
                cfg_str,
                "demo",
                "r1",
                "--expected-version",
                "nope",
            ],
            "--expected-version must be an integer",
        ),
        (
            vec![
                "release-activate",
                "--config",
                cfg_str,
                "demo",
                "bad/id",
                "--expected-version",
                "0",
            ],
            "invalid release id",
        ),
        (
            vec!["serve", "--config", cfg_str, "extra"],
            "unknown command or arguments: serve",
        ),
        (
            vec!["check-config", "--config", cfg_str, "extra"],
            "unknown command or arguments: check-config",
        ),
        (
            vec!["backup", "--config", cfg_str, ""],
            "backup output directory is required",
        ),
        (
            vec!["release-stage", "--config", cfg_str, "demo", ""],
            "release archive path is required",
        ),
        (
            vec!["check-config", "--config", "--", "--bogus"],
            "--config needs a value",
        ),
        (
            vec![
                "mint-operator-token",
                "--config",
                cfg_str,
                "https://issuer.example",
                "op",
                "token",
                "--ttl-hours",
                "--scopes",
                "admin.read",
                "8",
            ],
            "--ttl-hours needs a value",
        ),
        (
            vec![
                "release-activate",
                "demo",
                "r1",
                "--expected-version",
                "--config",
                cfg_str,
                "0",
            ],
            "--expected-version needs a value",
        ),
        (
            vec![
                "--config",
                "--scopes",
                "mint-operator-token",
                "https://issuer.example",
                "op",
                "token",
            ],
            "--config needs a value",
        ),
    ] {
        let out = run_cli(&probe_url, &args);
        assert!(!out.status.success(), "{args:?} must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_err),
            "{args:?} stderr {stderr:?} missing {expected_err:?}"
        );
    }
    match probe.accept() {
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok((_, peer)) => panic!("invalid CLI arguments attempted a Postgres connection from {peer}"),
        Err(e) => panic!("unexpected probe accept error: {e}"),
    }

    // 2. Against a real empty database, mistyped invocation never initializes `_sqlx_migrations`.
    let out = run_cli(&url, &["release-unknown", "--config", cfg_str, "demo"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown command or arguments: release-unknown"),
        "stderr: {stderr}"
    );

    let mut conn = PgConnection::connect(&url).await.expect("connect empty db");
    let reg: Option<String> = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
        .fetch_one(&mut conn)
        .await
        .expect("query migrations table");
    assert_eq!(reg, None, "invalid CLI command must never migrate Postgres");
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
