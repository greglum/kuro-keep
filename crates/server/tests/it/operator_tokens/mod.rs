//! Wave 37 integration tests for scoped operator access tokens (`kko_...`):
//! full OpenAPI mounted-route allowlist matrix, credential isolation (`kko_` vs `kkp_` vs
//! cookies), lifecycle revocation (revoke-self, disable, demotion), CLI minting, and recovery purge.

mod auth_hardening;
mod matrix;
mod paging_and_locks;

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
    middleware::from_fn_with_state,
    routing::get,
};
use kernel::{
    Config, Kernel,
    context::{Operator, OperatorScope, resolve_origin},
};
use serde_json::{Value, json};
use sqlx::{PgPool, migrate::Migrator, postgres::PgPoolOptions, types::Uuid};
use tower::ServiceExt;

const DEFAULT_DB: &str = "postgres://postgres:dev@127.0.0.1:55432/mw_server";
const RECOVERY_COPY_SH: &str = include_str!("../../../../../deploy/host/recovery-copy.sh");

pub(super) async fn database(suffix: &str, max_version: Option<i64>) -> (PgPool, String) {
    let server_url = std::env::var("MW_TEST_DATABASE_URL").unwrap_or_else(|_| DEFAULT_DB.into());
    let name = format!("mw_optok_{suffix}_{}", Uuid::new_v4().simple());
    let url = kernel::test_db::create_isolated_database(&server_url, &name).await;
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("connect test db");
    match max_version {
        Some(v) => Migrator::with_migrations(
            kernel::MIGRATOR
                .migrations
                .iter()
                .filter(|m| m.version < v)
                .cloned()
                .collect(),
        )
        .run(&pool)
        .await
        .expect("partial migrations"),
        None => kernel::MIGRATOR.run(&pool).await.expect("migrations"),
    }
    (pool, url)
}

pub(super) struct Env {
    pub kernel: Kernel,
    pub router: Router,
    pub mgmt_host: String,
    pub app_host: String,
    pub config_path: std::path::PathBuf,
}

pub(super) async fn env(suffix: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("mw-optok-{suffix}"));
    let artifacts = dir.join("artifacts");
    let staging = dir.join("staging");
    for d in [&dir, &artifacts, &staging] {
        std::fs::create_dir_all(d).expect("temp dir");
    }
    let (db, db_url) = database(suffix, None).await;
    let secret = dir.join("control-url");
    std::fs::write(&secret, &db_url).expect("write control url");

    let mgmt_host = format!("console-{suffix}.localhost");
    let app_host = format!("app-{suffix}.localhost");
    let toml = format!(
        r#"
        listen = "127.0.0.1:0"
        database_url = "file:{secret}"
        artifacts_dir = "{artifacts}"
        staging_dir = "{staging}"
        console_dir = "{dir}"
        connection_secrets_dir = "{dir}"
        dev_insecure_cookies = true
        [oidc]
        issuer = "http://127.0.0.1:9"
        client_id = "middleware-test"
        [[origins]]
        host = "{mgmt_host}"
        kind = "management"
        public_url = "http://{mgmt_host}"
        [[origins]]
        host = "{app_host}"
        kind = "app"
        app = "app1"
        public_url = "http://{app_host}"
        "#,
        secret = secret.display(),
        artifacts = artifacts.display(),
        staging = staging.display(),
        dir = dir.display(),
    );
    let config_path = dir.join("middleware.toml");
    std::fs::write(&config_path, toml).expect("write config");
    let config = Config::load(&config_path).expect("config");
    let kernel = Kernel {
        config: Arc::new(config),
        db,
    };
    let access = access::init(kernel.clone()).await.expect("access init");
    let (resources, _res_handle) = resources::init(kernel.clone()).await.expect("resources init");
    let (releases, _handle) = releases::init(kernel.clone()).await.expect("releases init");
    let router = Router::new()
        .merge(access)
        .merge(resources)
        .merge(releases.bounded)
        .merge(releases.upload)
        .route(
            "/api/v1/admin/openapi.json",
            get(|_op: Operator| async { StatusCode::OK }),
        )
        .layer(from_fn_with_state(
            access::ApiKeyAuthState::new(kernel.clone()),
            access::api_key_layer,
        ))
        .layer(from_fn_with_state(
            access::SessionState::new(kernel.clone()),
            access::session_layer,
        ))
        .layer(from_fn_with_state(kernel.clone(), resolve_origin))
        .with_state(kernel.clone());
    Env {
        kernel,
        router,
        mgmt_host,
        app_host,
        config_path,
    }
}

pub(super) struct CookieLogin {
    pub cookie: String,
    pub csrf: String,
}

impl Env {
    pub(super) async fn principal(&self, subject: &str, operator: bool) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO principals (id, issuer, subject, is_operator)
             VALUES ($1, 'http://127.0.0.1:9', $2, $3)",
        )
        .bind(id)
        .bind(subject)
        .bind(operator)
        .execute(&self.kernel.db)
        .await
        .expect("principal");
        id
    }

    pub(super) async fn cookie_login(&self, principal: Uuid) -> CookieLogin {
        let token = Uuid::new_v4().simple().to_string();
        let csrf = Uuid::new_v4().simple().to_string();
        sqlx::query(
            "INSERT INTO sessions (id, token_hash, principal_id, kind, host, csrf_token, expires_at)
             VALUES ($1, $2, $3, 'management', $4, $5, now() + interval '1 hour')",
        )
        .bind(Uuid::now_v7())
        .bind(kernel::sha256_hex(&token))
        .bind(principal)
        .bind(&self.mgmt_host)
        .bind(&csrf)
        .execute(&self.kernel.db)
        .await
        .expect("session");
        let name = self.kernel.config.cookie_name("__Host-mw_session");
        CookieLogin {
            cookie: format!("{name}={token}"),
            csrf,
        }
    }

    pub(super) async fn call_cookie(
        &self,
        login: &CookieLogin,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let payload = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let req = Request::builder()
            .method(method.to_ascii_uppercase().as_str())
            .uri(path)
            .header("host", &self.mgmt_host)
            .header("origin", format!("http://{}", self.mgmt_host))
            .header("cookie", &login.cookie)
            .header("x-csrf-token", &login.csrf)
            .header("content-type", "application/json")
            .body(payload)
            .expect("req");
        self.send(req).await
    }

    pub(super) async fn call_bearer(
        &self,
        host: &str,
        token: &str,
        method: &str,
        path: &str,
    ) -> (StatusCode, Value) {
        let upload = method.eq_ignore_ascii_case("post") && path.ends_with("/releases");
        let (content_type, body) = if upload {
            ("application/gzip", Body::from("not an archive"))
        } else if method.eq_ignore_ascii_case("get") {
            ("application/json", Body::empty())
        } else {
            ("application/json", Body::from(json!({}).to_string()))
        };
        let req = Request::builder()
            .method(method.to_ascii_uppercase().as_str())
            .uri(path)
            .header("host", host)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", content_type)
            .body(body)
            .expect("req");
        self.send(req).await
    }

    pub(super) async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let res = self.router.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.expect("body");
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn operator_token_credential_isolation_lifecycle_and_cli() {
    let suffix = format!("l{}", &Uuid::new_v4().simple().to_string()[..8]);
    let e = env(&suffix).await;
    let op1 = e.principal("op-1", true).await;
    let op2 = e.principal("op-2", true).await;
    let cookie1 = e.cookie_login(op1).await;
    let cookie2 = e.cookie_login(op2).await;

    // 1. Cookie mints token via API; list never leaks secret_hash.
    let (st, created) = e
        .call_cookie(
            &cookie1,
            "post",
            "/api/v1/admin/operator-tokens",
            Some(
                json!({ "name": "ci-deploy", "scopes": ["admin.read", "releases.publish"], "ttl_hours": 4 }),
            ),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    let raw_tok = created["token"].as_str().expect("plaintext token").to_owned();
    assert!(raw_tok.starts_with("kko_"));

    let (st, listed) = e
        .call_cookie(&cookie1, "get", "/api/v1/admin/operator-tokens", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let items = listed["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert!(items[0].get("secret_hash").is_none());

    // 2. Cookie + Bearer kko_ -> 401.
    let combined_req = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/me")
        .header("host", &e.mgmt_host)
        .header("cookie", &cookie1.cookie)
        .header("authorization", format!("Bearer {raw_tok}"))
        .body(Body::empty())
        .expect("req");
    let (st, _) = e.send(combined_req).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 3. Bearer kkp_ on management routes -> 401; Bearer kko_ on /v1/models and /mcp -> 401.
    let (st, _) = e
        .call_bearer(
            &e.mgmt_host,
            "kkp_12345678.secret_token_1234567890",
            "get",
            "/api/v1/admin/apps",
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    for gw_path in ["/v1/models", "/mcp"] {
        let method = if gw_path == "/mcp" { "post" } else { "get" };
        let (st, _) = e.call_bearer(&e.app_host, &raw_tok, method, gw_path).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "kko_ on {gw_path}");
    }

    // 4. Cookie calling revoke-self returns 422 validation_failed.
    let (st, body) = e
        .call_cookie(
            &cookie1,
            "post",
            "/api/v1/admin/operator-tokens/revoke-self",
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_failed");

    // 5. kko_ calling revoke-self succeeds and immediately invalidates the token.
    let (st, body) = e
        .call_bearer(
            &e.mgmt_host,
            &raw_tok,
            "post",
            "/api/v1/admin/operator-tokens/revoke-self",
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["revoked"], true);
    let (st, _) = e.call_bearer(&e.mgmt_host, &raw_tok, "get", "/api/v1/me").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 6. Cookie revoke endpoint works and immediately invalidates.
    let (st, created2) = e
        .call_cookie(
            &cookie1,
            "post",
            "/api/v1/admin/operator-tokens",
            Some(json!({ "name": "to-revoke" })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let tok2 = created2["token"].as_str().expect("tok2").to_owned();
    let tok2_id = created2["id"].as_str().expect("tok2 id").to_owned();
    let (st, _) = e.call_bearer(&e.mgmt_host, &tok2, "get", "/api/v1/me").await;
    assert_eq!(st, StatusCode::OK);
    let (st, rev_body) = e
        .call_cookie(
            &cookie1,
            "post",
            &format!("/api/v1/admin/operator-tokens/{tok2_id}/revoke"),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{rev_body}");
    assert_eq!(rev_body["revoked"], true);
    let (st, _) = e.call_bearer(&e.mgmt_host, &tok2, "get", "/api/v1/me").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 7. Disabling op1 revokes active tokens and logs count in audit detail.
    let minted_disable = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-1",
        "disable-test",
        &[OperatorScope::AdminRead],
        8,
    )
    .await
    .expect("mint disable");
    let (st, _) = e
        .call_bearer(&e.mgmt_host, &minted_disable.token, "get", "/api/v1/me")
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, dis_body) = e
        .call_cookie(
            &cookie2,
            "post",
            &format!("/api/v1/admin/principals/{op1}/disable"),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{dis_body}");
    let (st, _) = e
        .call_bearer(&e.mgmt_host, &minted_disable.token, "get", "/api/v1/me")
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let audit_detail: Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE action = 'principal.disable' AND target_id = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(op1.to_string())
    .fetch_one(&e.kernel.db)
    .await
    .expect("disable audit");
    assert_eq!(audit_detail["operator_tokens_revoked"], 1);

    // 8. Re-enable op1, mint new token, then demote op1 -> immediately revokes token.
    let (st, _) = e
        .call_cookie(
            &cookie2,
            "post",
            &format!("/api/v1/admin/principals/{op1}/enable"),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let minted_demote = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-1",
        "demote-test",
        &[OperatorScope::AdminRead],
        8,
    )
    .await
    .expect("mint demote");
    let (st, _) = e
        .call_cookie(
            &cookie2,
            "patch",
            &format!("/api/v1/admin/principals/{op1}"),
            Some(json!({ "is_operator": false })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = e
        .call_bearer(&e.mgmt_host, &minted_demote.token, "get", "/api/v1/me")
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 9. CLI `mint-operator-token` works end-to-end against the same database.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kurokeep"))
        .args([
            "mint-operator-token",
            "--config",
            e.config_path.to_str().expect("utf8 path"),
            "http://127.0.0.1:9",
            "op-2",
            "cli-minted",
            "--scopes",
            "metrics.scrape",
            "--ttl-hours",
            "2",
        ])
        .output()
        .expect("run cli");
    assert!(
        out.status.success(),
        "cli stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    let last_line = stdout_text.lines().last().expect("cli output line");
    let cli_json: Value = serde_json::from_str(last_line).expect("cli json");
    let cli_tok = cli_json["token"].as_str().expect("cli token");
    assert!(cli_tok.starts_with("kko_"));
    assert_eq!(cli_json["scopes"], json!(["metrics.scrape"]));
    let (st, _) = e
        .call_bearer(&e.mgmt_host, cli_tok, "get", "/api/v1/admin/metrics")
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = e.call_bearer(&e.mgmt_host, cli_tok, "get", "/api/v1/me").await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn recovery_copy_purges_operator_tokens_and_tolerates_pre_2032_backups() {
    let start = RECOVERY_COPY_SH.find("DO $op_tok$").expect("op_tok purge block");
    let end = start
        + RECOVERY_COPY_SH[start..]
            .find("END $op_tok$;")
            .expect("op_tok end")
        + "END $op_tok$;".len();
    let purge_sql = &RECOVERY_COPY_SH[start..end];

    let suffix = format!("r{}", &Uuid::new_v4().simple().to_string()[..8]);
    let (db, _) = database(&suffix, None).await;
    let pid = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO principals (id, issuer, subject, is_operator)
         VALUES ($1, 'http://127.0.0.1:9', 'op-rec', true)",
    )
    .bind(pid)
    .execute(&db)
    .await
    .expect("principal");
    sqlx::query(
        "INSERT INTO operator_tokens (id, principal_id, name, token_prefix, secret_hash, scopes, expires_at)
         VALUES ($1, $2, 'rec', 'kko_12345678', repeat('a', 64), ARRAY['admin.read'], now() + interval '1 hour')",
    )
    .bind(Uuid::now_v7())
    .bind(pid)
    .execute(&db)
    .await
    .expect("insert token");

    sqlx::raw_sql(sqlx::AssertSqlSafe(purge_sql))
        .execute(&db)
        .await
        .expect("purge on post-2032");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM operator_tokens")
        .fetch_one(&db)
        .await
        .expect("count");
    assert_eq!(remaining, 0);

    let (pre_db, _) = database(&format!("{suffix}_pre"), Some(2032)).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(purge_sql))
        .execute(&pre_db)
        .await
        .expect("purge on pre-2032");
}
