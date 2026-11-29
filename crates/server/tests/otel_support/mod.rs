//! Isolated test harness and mock OTLP collector for `otel_telemetry` integration tests.

#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
#[path = "../../../fixtures/src/model.rs"]
pub mod model_fixture;
#[path = "../../../fixtures/src/serve.rs"]
pub mod serve;

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, Method, Request, StatusCode, header},
    middleware::from_fn_with_state,
    routing::post,
};
use kernel::{Kernel, config::Config, context::resolve_origin, sha256_hex};
use serde_json::{Value, json};
use sqlx::{postgres::PgPoolOptions, types::Uuid};
use tower::ServiceExt;

const DEFAULT_DB: &str = "postgres://postgres:dev@127.0.0.1:55432/mw_otel_telemetry";
const CSRF: &str = "otel-csrf-token";

#[derive(Default)]
pub struct CollectorState {
    traces: Mutex<Vec<(HeaderMap, Value)>>,
    metrics: Mutex<Vec<(HeaderMap, Value)>>,
    trace_reply: Mutex<Option<Value>>,
}

impl CollectorState {
    pub fn traces(&self) -> Vec<(HeaderMap, Value)> {
        self.traces.lock().unwrap().clone()
    }
    pub fn metrics(&self) -> Vec<(HeaderMap, Value)> {
        self.metrics.lock().unwrap().clone()
    }
    pub fn set_trace_reply(&self, reply: Value) {
        *self.trace_reply.lock().unwrap() = Some(reply);
    }
}

pub async fn spawn_collector() -> (SocketAddr, Arc<CollectorState>) {
    let st = Arc::new(CollectorState::default());
    let app = Router::new()
        .route(
            "/v1/traces",
            post(
                |State(s): State<Arc<CollectorState>>, h: HeaderMap, Json(b): Json<Value>| async move {
                    s.traces.lock().unwrap().push((h, b));
                    let reply = s.trace_reply.lock().unwrap().clone().unwrap_or_else(|| json!({}));
                    (StatusCode::OK, Json(reply))
                },
            ),
        )
        .route(
            "/v1/metrics",
            post(
                |State(s): State<Arc<CollectorState>>, h: HeaderMap, Json(b): Json<Value>| async move {
                    s.metrics.lock().unwrap().push((h, b));
                    (StatusCode::OK, Json(json!({})))
                },
            ),
        )
        .with_state(st.clone());
    let bound = serve::serve("127.0.0.1:0".parse().unwrap(), app)
        .await
        .expect("spawn otlp collector");
    (bound, st)
}

pub struct Harness {
    pub router: Router,
    pub res_handle: resources::Handle,
    pub rec: Arc<model_fixture::Recorder>,
    pub mgmt_host: String,
    pub app_host: String,
    pub op_cookie: String,
    pub model_id: String,
    pub sql_res_id: String,
    pub api_token: String,
}

impl Harness {
    pub async fn send(&self, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let resp = self.router.clone().oneshot(req).await.expect("infallible");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 1 << 22).await.expect("body");
        (status, headers, bytes.to_vec())
    }

    pub async fn admin(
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
                40100,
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

    pub async fn bearer(
        &self,
        path: &str,
        extra: &[(&str, &str)],
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::HOST, &self.app_host)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.api_token))
            .header(header::CONTENT_TYPE, "application/json")
            .extension(axum::extract::ConnectInfo(SocketAddr::from((
                [127, 0, 0, 1],
                40101,
            ))));
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let req = b.body(Body::from(body.to_string())).expect("bearer req");
        let (s, hdrs, bytes) = self.send(req).await;
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (s, hdrs, val)
    }
}

pub async fn setup(telemetry_json: Value) -> Harness {
    let base = std::env::var("MW_TEST_DATABASE_URL").unwrap_or_else(|_| DEFAULT_DB.into());
    let tag = &Uuid::new_v4().simple().to_string()[..10];
    let (pre_q, query) = match base.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (base.as_str(), None),
    };
    let host_prefix = pre_q.rsplit_once('/').expect("db url").0;
    let url = match query {
        Some(q) => format!("{host_prefix}/mw_otel_{tag}?{q}"),
        None => format!("{host_prefix}/mw_otel_{tag}"),
    };
    kernel::test_db::create_database(&url, true).await;
    let db = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("connect test db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    let dir = std::env::temp_dir().join(format!("kkp-otel-test-{tag}"));
    let artifacts_dir = dir.join("artifacts");
    let staging_dir = dir.join("staging");
    let console_dir = dir.join("console");
    let secrets_dir = dir.join("secrets");
    for d in [&artifacts_dir, &staging_dir, &console_dir, &secrets_dir] {
        std::fs::create_dir_all(d).expect("temp dir");
    }
    let secret = dir.join("control-url");
    std::fs::write(&secret, &url).expect("write control secret");

    let reader_role = format!("kkp_otel_reader_{tag}");
    let reader_pw = "OtelReaderPw123";
    let (_, rest) = url.split_once("://").expect("scheme");
    let (_, host_and_db) = rest.split_once('@').expect("creds");
    let reader_url = format!("postgres://{reader_role}:{reader_pw}@{host_and_db}");
    for stmt in [
        "CREATE SCHEMA IF NOT EXISTS otel_facts".to_owned(),
        "CREATE TABLE IF NOT EXISTS otel_facts.items (id int PRIMARY KEY, region text NOT NULL)".to_owned(),
        "INSERT INTO otel_facts.items (id, region) VALUES (1, 'north') ON CONFLICT (id) DO NOTHING"
            .to_owned(),
        "CREATE OR REPLACE VIEW otel_facts.v_items AS SELECT id, region FROM otel_facts.items".to_owned(),
        format!("CREATE ROLE {reader_role} LOGIN PASSWORD '{reader_pw}' NOINHERIT"),
        format!("ALTER ROLE {reader_role} SET default_transaction_read_only = on"),
        format!("GRANT USAGE ON SCHEMA otel_facts TO {reader_role}"),
        format!("GRANT SELECT ON otel_facts.v_items TO {reader_role}"),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(stmt))
            .execute(&db)
            .await
            .expect("seed sql schema");
    }
    let reader_secret = secrets_dir.join("sql-reader-url");
    std::fs::write(&reader_secret, reader_url).expect("write reader secret");

    let mgmt_host = format!("console-{tag}.localhost");
    let app_id = format!("otelapp-{tag}");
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
        "telemetry": telemetry_json,
        "origins": [
            { "host": mgmt_host, "kind": "management", "public_url": format!("http://{mgmt_host}") },
            { "host": app_host, "kind": "app", "app": app_id, "public_url": format!("http://{app_host}") }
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
    let (resource_routes, res_handle) = resources::init(kernel.clone()).await.expect("resources");
    let (releases_routes, _rel_handle) = releases::init(kernel.clone()).await.expect("releases");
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

    let (good_addr, rec) = model_fixture::spawn("127.0.0.1:0".parse().unwrap())
        .await
        .expect("spawn model fixture");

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
        .expect("user_app_access");

    let model_id = format!("chat-model-{tag}");
    let sql_res_id = format!("facts-db-{tag}");
    let mut h = Harness {
        router,
        res_handle,
        rec,
        mgmt_host,
        app_host,
        op_cookie: format!("mw_session={op_tok}"),
        model_id: model_id.clone(),
        sql_res_id: sql_res_id.clone(),
        api_token: String::new(),
    };

    let model_cfg = json!({
        "provider": "http_fixture",
        "endpoint": format!("http://{good_addr}"),
        "generate": { "model": "fixture-gen" },
        "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 }
    });
    let (s, _, b) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            Some(json!({ "id": &model_id, "kind": "model", "display_name": "Chat", "config": model_cfg })),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "model resource: {}",
        String::from_utf8_lossy(&b)
    );

    let sql_cfg = json!({
        "database_url": format!("file:{}", reader_secret.display()),
        "schema": "otel_facts",
        "operations": [{
            "name": "lookup_item",
            "description": "Lookup items by region",
            "sql": "SELECT id, region FROM v_items WHERE region = $1 ORDER BY id",
            "params": [{ "name": "region", "type": "text", "required": true, "max_len": 64 }]
        }]
    });
    let (s, _, b) = h
        .admin(
            Method::POST,
            "/api/v1/admin/resources",
            Some(json!({ "id": &sql_res_id, "kind": "sql", "display_name": "Facts DB", "config": sql_cfg })),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "sql resource: {}",
        String::from_utf8_lossy(&b)
    );

    for (res, op) in [(&model_id, "model.generate"), (&sql_res_id, "sql.query")] {
        sqlx::query("INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1, $2, $3)")
            .bind(&app_id)
            .bind(res)
            .bind(op)
            .execute(&db)
            .await
            .expect("app grant");
        sqlx::query(
            "INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, $3)",
        )
        .bind(user_id)
        .bind(res)
        .bind(op)
        .execute(&db)
        .await
        .expect("user grant");
    }

    let (bs, _, _) = h
        .admin(
            Method::PUT,
            &format!("/api/v1/admin/budgets/{app_id}"),
            Some(json!({ "token_limit": 200_000, "cost_limit_micros": 1_000_000, "max_concurrent": 4 })),
        )
        .await;
    assert_eq!(bs, StatusCode::OK);

    let (ks, _, kb) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            Some(json!({
                "name": "otel-agent",
                "app_id": app_id,
                "principal_id": user_id,
                "scopes": ["model.generate", "sql.query"]
            })),
        )
        .await;
    assert_eq!(ks, StatusCode::CREATED);
    let key_json: Value = serde_json::from_slice(&kb).expect("key json");
    h.api_token = key_json["token"].as_str().unwrap().to_owned();
    h
}
