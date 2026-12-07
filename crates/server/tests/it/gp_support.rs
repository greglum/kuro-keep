//! Shared test harness for `guardrails_and_prompts` and `usage_quotas` integration tests.
#![allow(dead_code)]

use crate::fixtures::model as model_fixture;

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    middleware::from_fn_with_state,
};
use kernel::{Kernel, config::Config, context::resolve_origin, sha256_hex};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Uuid};
use tower::ServiceExt;

const DEFAULT_DB: &str = "postgres://postgres:dev@127.0.0.1:55432/mw_guardrails_prompts";
pub const CSRF: &str = "test-csrf-token";

pub struct Harness {
    pub kernel: Kernel,
    pub db: PgPool,
    pub router: Router,
    pub rec: Arc<model_fixture::Recorder>,
    pub mgmt_host: String,
    pub app_id: String,
    pub app_host: String,
    pub op_cookie: String,
    pub app_cookie: String,
    #[allow(dead_code)]
    pub user_id: Uuid,
    pub model_id: String,
    pub key_id: String,
    pub token: String,
    pub res_handle: resources::Handle,
}

pub async fn setup() -> Harness {
    let server_url = std::env::var("MW_TEST_DATABASE_URL").unwrap_or_else(|_| DEFAULT_DB.into());
    let test_id = Uuid::new_v4().simple().to_string();
    let tag = &test_id[..10];
    // Startup recovery closes open operations across the entire control database.
    let url = kernel::test_db::create_isolated_database(&server_url, &format!("mw_gp_{test_id}")).await;
    let db = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    let dir = std::env::temp_dir().join(format!("kg-gp-test-{tag}"));
    let artifacts_dir = dir.join("artifacts");
    let staging_dir = dir.join("staging");
    let console_dir = dir.join("console");
    let secrets_dir = dir.join("secrets");
    for d in [&artifacts_dir, &staging_dir, &console_dir, &secrets_dir] {
        std::fs::create_dir_all(d).expect("temp dir");
    }
    let secret = dir.join("control-url");
    std::fs::write(&secret, &url).expect("secret");

    let mgmt_host = format!("console-{tag}.localhost");
    let app_id = format!("gpapp-{tag}");
    let app_host = format!("{app_id}.localhost");

    let mut cfg: Config = serde_json::from_value(json!({
        "listen": "127.0.0.1:0",
        "database_url": format!("file:{}", secret.display()),
        "artifacts_dir": artifacts_dir,
        "staging_dir": staging_dir,
        "console_dir": console_dir,
        "connection_secrets_dir": secrets_dir,
        "dev_insecure_cookies": true,
        "dev_fixture_providers": true,
        "oidc": { "issuer": "http://localhost:9090", "client_id": "test" },
        "origins": [
            { "host": mgmt_host, "kind": "management", "public_url": format!("http://{mgmt_host}") },
            { "host": app_host, "kind": "app", "app": app_id, "public_url": format!("http://{app_host}") }
        ]
    }))
    .expect("config");
    cfg.limits.min_free_disk_bytes = 1;
    cfg.limits.upload_compressed_bytes = 512 * 1024;
    cfg.validate().expect("valid config");

    let kernel = Kernel {
        config: Arc::new(cfg),
        db: db.clone(),
    };
    let access_routes = access::init(kernel.clone()).await.expect("access");
    let (resource_routes, res_handle) = resources::init(kernel.clone()).await.expect("resources");
    let (releases_routes, _handle) = releases::init(kernel.clone()).await.expect("releases");
    let router = Router::new()
        .merge(access_routes)
        .merge(resource_routes)
        .merge(releases_routes.bounded)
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

    let (fixture_addr, rec) = model_fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let (op_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
    for (id, is_op) in [(op_id, true), (user_id, false)] {
        sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, 'http://localhost:9090', $2, $3)")
            .bind(id).bind(format!("sub-{id}")).bind(is_op).execute(&db).await.expect("principal");
    }
    sqlx::query("INSERT INTO apps (id, display_name, enabled) VALUES ($1, $1, true)")
        .bind(&app_id)
        .execute(&db)
        .await
        .expect("app");
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(user_id)
        .bind(&app_id)
        .execute(&db)
        .await
        .expect("user_app_access");

    let op_tok = format!("op-{tag}");
    let app_tok = format!("app-{tag}");
    sqlx::query("INSERT INTO sessions (id, token_hash, principal_id, kind, host, csrf_token, expires_at) VALUES ($1,$2,$3,'management',$4,$5,now() + interval '1 hour')")
        .bind(Uuid::new_v4()).bind(sha256_hex(&op_tok)).bind(op_id).bind(&mgmt_host).bind(CSRF).execute(&db).await.expect("op sess");
    sqlx::query("INSERT INTO sessions (id, token_hash, principal_id, kind, app_id, host, csrf_token, expires_at) VALUES ($1,$2,$3,'app',$4,$5,$6,now() + interval '1 hour')")
        .bind(Uuid::new_v4()).bind(sha256_hex(&app_tok)).bind(user_id).bind(&app_id).bind(&app_host).bind(CSRF).execute(&db).await.expect("app sess");

    let model_id = format!("gpt-gp-{tag}");
    let mut h = Harness {
        kernel,
        db,
        router,
        rec,
        mgmt_host,
        app_id: app_id.clone(),
        app_host,
        op_cookie: format!("mw_session={op_tok}"),
        app_cookie: format!("mw_session={app_tok}"),
        user_id,
        model_id: model_id.clone(),
        key_id: String::new(),
        token: String::new(),
        res_handle,
    };

    let model_cfg = json!({
        "provider": "http_fixture",
        "endpoint": format!("http://{fixture_addr}"),
        "generate": { "model": "fixture-gen" },
        "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 }
    });
    let (rs, rv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            json!({ "id": model_id, "kind": "model", "display_name": "GP Model", "config": model_cfg }),
        )
        .await;
    assert_eq!(rs, StatusCode::CREATED, "resource: {rv}");

    sqlx::query(
        "INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1,$2,'model.generate')",
    )
    .bind(&app_id)
    .bind(&model_id)
    .execute(&h.db)
    .await
    .expect("app grant");
    sqlx::query("INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1,$2,'model.generate')")
        .bind(user_id).bind(&model_id).execute(&h.db).await.expect("user grant");

    let (bs, bv) = h
        .admin(
            Method::PUT,
            &format!("/api/v1/admin/budgets/{app_id}"),
            json!({ "token_limit": 100_000, "cost_limit_micros": 1_000_000, "max_concurrent": 4 }),
        )
        .await;
    assert_eq!(bs, StatusCode::OK, "budget: {bv}");

    let (ks, kv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            json!({ "name": "gp-key", "app_id": app_id, "principal_id": user_id }),
        )
        .await;
    assert_eq!(ks, StatusCode::CREATED, "key: {kv}");
    h.key_id = kv["id"].as_str().expect("id").to_owned();
    h.token = kv["token"].as_str().expect("token").to_owned();
    h
}

impl Harness {
    pub async fn send(&self, req: Request<Body>) -> (StatusCode, Vec<u8>) {
        let resp = self.router.clone().oneshot(req).await.expect("infallible");
        let s = resp.status();
        let bytes = to_bytes(resp.into_body(), 1 << 22).await.expect("body");
        (s, bytes.to_vec())
    }

    pub fn req(
        &self,
        method: Method,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Request<Body> {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, host)
            .extension(axum::extract::ConnectInfo(SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))));
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string())),
            None => b.body(Body::empty()),
        }
        .expect("request")
    }

    async fn session_call(
        &self,
        host: &str,
        cookie: &str,
        method: Method,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let origin = format!("http://{host}");
        let hdrs = [
            ("cookie", cookie),
            ("x-csrf-token", CSRF),
            ("origin", origin.as_str()),
        ];
        let (s, bytes) = self
            .send(self.req(method, host, path, &hdrs, (!body.is_null()).then_some(body)))
            .await;
        (s, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    pub async fn admin(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        self.session_call(&self.mgmt_host, &self.op_cookie, method, path, body)
            .await
    }

    pub async fn app_api(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        self.session_call(&self.app_host, &self.app_cookie, method, path, body)
            .await
    }

    pub async fn chat(&self, body: Value) -> (StatusCode, Vec<u8>) {
        let auth = format!("Bearer {}", self.token);
        self.send(self.req(
            Method::POST,
            &self.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth)],
            Some(body),
        ))
        .await
    }
}

pub fn json_of(b: &[u8]) -> Value {
    serde_json::from_slice(b).unwrap_or_else(|_| panic!("bad JSON: {}", String::from_utf8_lossy(b)))
}
