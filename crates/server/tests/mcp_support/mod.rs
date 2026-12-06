//! Shared setup and request helpers for MCP integration tests.

#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
#[path = "../../../fixtures/src/model.rs"]
mod model_fixture;
#[path = "../../../fixtures/src/serve.rs"]
mod serve;

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
    middleware::from_fn_with_state,
};
use kernel::{Kernel, config::Config, context::resolve_origin, sha256_hex};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Uuid};
use tower::ServiceExt;

const DEFAULT_DB: &str = "postgres://postgres:dev@127.0.0.1:55432/mw_mcp_and_routing";
const CSRF: &str = "test-csrf-token";

pub struct Harness {
    pub db: PgPool,
    pub router: Router,
    pub rec: Arc<model_fixture::Recorder>,
    pub mgmt_host: String,
    pub app_host: String,
    pub preview_host: String,
    pub app_id: String,
    pub user_id: Uuid,
    pub op_cookie: String,
    pub bad_model_id: String,
    pub good_model_id: String,
    pub sql_res_id: String,
    pub reader_role: String,
}

fn reader_db_url(admin_url: &str, role: &str, pw: &str) -> String {
    let (_, rest) = admin_url.split_once("://").expect("scheme");
    let (_, host_and_db) = rest.split_once('@').expect("credentials");
    format!("postgres://{role}:{pw}@{host_and_db}")
}

pub async fn setup() -> Harness {
    let base = std::env::var("MW_TEST_DATABASE_URL").unwrap_or_else(|_| DEFAULT_DB.into());
    let test_id = Uuid::new_v4().simple().to_string();
    let tag = &test_id[..10];
    // Startup recovery reconciles the whole database, including requests started by sibling tests.
    let url = kernel::test_db::create_isolated_database(&base, &format!("mw_mcp_{test_id}")).await;
    let db = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("connect test db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    let dir = std::env::temp_dir().join(format!("kg-mcp-test-{tag}"));
    let artifacts_dir = dir.join("artifacts");
    let staging_dir = dir.join("staging");
    let console_dir = dir.join("console");
    let secrets_dir = dir.join("secrets");
    for d in [&artifacts_dir, &staging_dir, &console_dir, &secrets_dir] {
        std::fs::create_dir_all(d).expect("temp dir");
    }
    let secret = dir.join("control-url");
    std::fs::write(&secret, &url).expect("write control secret");

    // Seed an isolated read-only role and schema for real SQL execution over MCP.
    let reader_role = format!("kg_mcp_reader_{tag}");
    let reader_pw = "McpReaderPw123";
    let mut seed = db.begin().await.expect("begin SQL fixture setup");
    for stmt in [
        "CREATE SCHEMA IF NOT EXISTS mcp_facts".to_owned(),
        "CREATE TABLE IF NOT EXISTS mcp_facts.items (id int PRIMARY KEY, region text NOT NULL, total int NOT NULL)".to_owned(),
        "INSERT INTO mcp_facts.items (id, region, total) VALUES (1, 'north', 42), (2, 'south', 17) ON CONFLICT (id) DO NOTHING".to_owned(),
        "CREATE OR REPLACE VIEW mcp_facts.v_items AS SELECT id, region, total FROM mcp_facts.items".to_owned(),
        format!("CREATE ROLE {reader_role} LOGIN PASSWORD '{reader_pw}' NOINHERIT"),
        format!("ALTER ROLE {reader_role} SET default_transaction_read_only = on"),
        format!("GRANT USAGE ON SCHEMA mcp_facts TO {reader_role}"),
        format!("GRANT SELECT ON mcp_facts.v_items TO {reader_role}"),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(stmt))
            .execute(&mut *seed)
            .await
            .expect("seed sql schema");
    }
    seed.commit().await.expect("commit SQL fixture setup");
    let reader_secret = secrets_dir.join("sql-reader-url");
    std::fs::write(&reader_secret, reader_db_url(&url, &reader_role, reader_pw))
        .expect("write reader secret");

    let mgmt_host = format!("console-{tag}.localhost");
    let app_id = format!("mcpapp-{tag}");
    let app_host = format!("{app_id}.localhost");
    let preview_host = format!("preview-{tag}.localhost");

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
            { "host": app_host, "kind": "app", "app": app_id, "public_url": format!("http://{app_host}") },
            { "host": preview_host, "kind": "preview", "public_url": format!("http://{preview_host}") }
        ]
    }))
    .expect("test config");
    cfg.limits.min_free_disk_bytes = 1;
    cfg.limits.upload_compressed_bytes = 512 * 1024;
    cfg.validate().expect("valid config");

    let kernel = Kernel {
        config: Arc::new(cfg),
        db: db.clone(),
    };
    let access_routes = access::init(kernel.clone()).await.expect("access");
    let (resource_routes, _res_handle) = resources::init(kernel.clone()).await.expect("resources");
    let (releases_routes, _handle) = releases::init(kernel.clone()).await.expect("releases");
    let router = Router::new()
        .merge(access_routes)
        .merge(resource_routes)
        .merge(releases_routes.bounded)
        .layer(from_fn_with_state(
            access::ApiKeyAuthState::new(kernel.clone()),
            access::api_key_layer,
        ))
        .layer(from_fn_with_state(kernel.clone(), access::session_layer))
        .layer(from_fn_with_state(kernel.clone(), resolve_origin))
        .with_state(kernel);

    let (good_addr, rec) = model_fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("spawn model fixture");
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind closed port");
    let dead_addr = closed_listener.local_addr().expect("dead addr");
    drop(closed_listener);

    let (op_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
    for (id, is_op) in [(op_id, true), (user_id, false)] {
        sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, 'http://localhost:9090', $2, $3)")
            .bind(id)
            .bind(format!("sub-{id}"))
            .bind(is_op)
            .execute(&db)
            .await
            .expect("insert principal");
    }

    let op_tok = format!("sess-{tag}");
    sqlx::query("INSERT INTO sessions (id, token_hash, principal_id, kind, host, csrf_token, expires_at) VALUES ($1, $2, $3, 'management', $4, $5, now() + interval '1 hour')")
        .bind(Uuid::new_v4())
        .bind(sha256_hex(&op_tok))
        .bind(op_id)
        .bind(&mgmt_host)
        .bind(CSRF)
        .execute(&db)
        .await
        .expect("insert session");

    sqlx::query("INSERT INTO apps (id, display_name, enabled) VALUES ($1, $1, true)")
        .bind(&app_id)
        .execute(&db)
        .await
        .expect("insert app");
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(user_id)
        .bind(&app_id)
        .execute(&db)
        .await
        .expect("insert user_app_access");

    let bad_model_id = format!("bad-primary-{tag}");
    let good_model_id = format!("good-backup-{tag}");
    let sql_res_id = format!("sales-db-{tag}");

    let h = Harness {
        db,
        router,
        rec,
        mgmt_host,
        app_host,
        preview_host,
        app_id,
        user_id,
        op_cookie: format!("mw_session={op_tok}"),
        bad_model_id: bad_model_id.clone(),
        good_model_id: good_model_id.clone(),
        sql_res_id: sql_res_id.clone(),
        reader_role,
    };

    for (id, addr) in [(&bad_model_id, dead_addr), (&good_model_id, good_addr)] {
        let cfg = json!({
            "provider": "http_fixture",
            "endpoint": format!("http://{addr}"),
            "generate": { "model": "fixture-gen" },
            "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 }
        });
        let (s, v) = h
            .admin(
                Method::POST,
                "/api/v1/admin/resources",
                Some(json!({ "id": id, "kind": "model", "display_name": id, "config": cfg })),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "create model {id}: {v}");
    }

    let sql_cfg = json!({
        "database_url": format!("file:{}", reader_secret.display()),
        "schema": "mcp_facts",
        "operations": [{
            "name": "lookup_item",
            "description": "Lookup items by region",
            "sql": "SELECT id, region, total FROM v_items WHERE region = $1 ORDER BY id",
            "params": [{ "name": "region", "type": "text", "required": true, "max_len": 32 }]
        }]
    });
    let (s, v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            Some(json!({ "id": &sql_res_id, "kind": "sql", "display_name": "Sales DB", "config": sql_cfg })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "create sql: {v}");

    for (res, op) in [
        (&bad_model_id, "model.generate"),
        (&good_model_id, "model.generate"),
        (&sql_res_id, "sql.query"),
    ] {
        sqlx::query("INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1, $2, $3)")
            .bind(&h.app_id)
            .bind(res)
            .bind(op)
            .execute(&h.db)
            .await
            .expect("app grant");
        sqlx::query(
            "INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, $3)",
        )
        .bind(h.user_id)
        .bind(res)
        .bind(op)
        .execute(&h.db)
        .await
        .expect("user grant");
    }

    let (bs, bv) = h
        .admin(
            Method::PUT,
            &format!("/api/v1/admin/budgets/{}", h.app_id),
            Some(json!({ "token_limit": 200_000, "cost_limit_micros": 1_000_000, "max_concurrent": 4 })),
        )
        .await;
    assert_eq!(bs, StatusCode::OK, "budget: {bv}");

    h
}

impl Harness {
    pub async fn send(&self, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let resp = self.router.clone().oneshot(req).await.expect("infallible");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 1 << 22).await.expect("body");
        (status, headers, bytes.to_vec())
    }

    pub async fn admin(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (s, _, bytes) = self.admin_raw(method, path, body).await;
        let val = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
        (s, val)
    }

    pub async fn admin_raw(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let origin = format!("http://{}", self.mgmt_host);
        let b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, &self.mgmt_host)
            .header(header::COOKIE, &self.op_cookie)
            .header(header::ORIGIN, &origin)
            .header("x-csrf-token", CSRF)
            .extension(axum::extract::ConnectInfo(SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))));
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string())),
            None => b.body(Body::empty()),
        }
        .expect("admin req");
        self.send(req).await
    }

    pub async fn bearer_with_headers(
        &self,
        method: Method,
        host: &str,
        path: &str,
        token: Option<&str>,
        extra: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        self.bearer_raw(method, host, path, token, extra, body.map(|v| v.to_string()))
            .await
    }

    /// A bearer request with a body sent byte for byte, such as JSON with a repeated key.
    pub async fn bearer_raw(
        &self,
        method: Method,
        host: &str,
        path: &str,
        token: Option<&str>,
        extra: &[(&str, &str)],
        body: Option<String>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, host)
            .extension(axum::extract::ConnectInfo(SocketAddr::from((
                [127, 0, 0, 1],
                40001,
            ))));
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v)),
            None => b.body(Body::empty()),
        }
        .expect("bearer req");
        self.send(req).await
    }

    pub async fn bearer(
        &self,
        method: Method,
        host: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        self.bearer_with_headers(method, host, path, token, &[], body)
            .await
    }

    pub async fn create_key(&self, name: &str, scopes: &[&str]) -> (String, String) {
        let (s, v) = self
            .admin(
                Method::POST,
                "/api/v1/admin/api-keys",
                Some(json!({
                    "name": name,
                    "app_id": self.app_id,
                    "principal_id": self.user_id,
                    "scopes": scopes,
                })),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "create key: {v}");
        (
            v["id"].as_str().expect("id").to_owned(),
            v["token"].as_str().expect("token").to_owned(),
        )
    }

    pub async fn mcp(&self, host: &str, token: &str, body: Value) -> (StatusCode, HeaderMap, Value) {
        self.mcp_with(host, token, &[], body).await
    }

    /// `POST /mcp` with extra headers (modern mirrors, `Origin`); a repeated name is sent twice.
    pub async fn mcp_with(
        &self,
        host: &str,
        token: &str,
        extra: &[(&str, &str)],
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        self.mcp_raw(host, token, extra, &body.to_string()).await
    }

    /// `POST /mcp` with a raw body, for JSON a `Value` cannot hold (a repeated key).
    pub async fn mcp_raw(
        &self,
        host: &str,
        token: &str,
        extra: &[(&str, &str)],
        body: &str,
    ) -> (StatusCode, HeaderMap, Value) {
        let (s, hdrs, bytes) = self
            .bearer_raw(
                Method::POST,
                host,
                "/mcp",
                Some(token),
                extra,
                Some(body.to_owned()),
            )
            .await;
        let val = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("mcp json")
        };
        (s, hdrs, val)
    }
}
