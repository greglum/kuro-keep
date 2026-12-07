//! Test environment: real PostgreSQL + pgvector (MW_TEST_DATABASE_URL), the deterministic
//! model provider in-process on an ephemeral port, and the resources router behind the
//! kernel's origin resolver. Sessions are injected from test headers (the access crate is
//! not under test here). Tests hold one lock because `init` recovers every open operation.

#![allow(dead_code)]

pub mod conformance;
pub mod connections;
#[path = "../../../../fixtures/src/model.rs"]
pub mod model_fixture;
#[path = "../../../../fixtures/src/openai.rs"]
pub mod openai_fixture;
#[path = "../../../../fixtures/src/serve.rs"]
mod serve;
#[path = "../../../../fixtures/src/stores.rs"]
pub mod store_fixture;
#[path = "../../../../fixtures/src/vendors.rs"]
pub mod vendor_fixture;

use std::{path::PathBuf, sync::Arc};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};
use kernel::{
    Config, Kernel,
    config::Limits,
    context::{Principal, RequestCtx, Session, resolve_origin},
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::sync::{Mutex, MutexGuard};
use tower::ServiceExt;
use uuid::Uuid;

pub use model_fixture::Recorder;

static LOCK: Mutex<()> = Mutex::const_new(());
const CSRF: &str = "csrf-test-token";
const READER_PASSWORD: &str = "mw_test_reader";

pub struct Env {
    pub kernel: Kernel,
    pub router: Router,
    pub rec: Arc<Recorder>,
    pub fixture_url: String,
    pub app: String,
    pub user: Uuid,
    pub operator: Uuid,
    pub dir: PathBuf,
    pub base_url: url::Url,
    _guard: MutexGuard<'static, ()>,
}

fn base_url() -> url::Url {
    let raw = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources".into());
    url::Url::parse(&raw).expect("MW_TEST_DATABASE_URL must be a URL")
}

fn with_db(base: &url::Url, user: Option<(&str, &str)>, db: &str) -> String {
    let mut u = base.clone();
    if let Some((name, pw)) = user {
        u.set_username(name).expect("username");
        u.set_password(Some(pw)).expect("password");
    }
    u.set_path(db);
    u.to_string()
}

async fn prepare(base: &url::Url) -> PgPool {
    kernel::test_db::create_database(base.as_str(), false).await;
    let pool = PgPoolOptions::new()
        .max_connections(24)
        .connect(base.as_str())
        .await
        .expect("connect to the test database");
    // Only kernel and resources migrations: other crates' migrations are not under test here.
    let ours: Vec<_> = kernel::MIGRATOR
        .iter()
        .filter(|m| m.version < 1000 || (2000..2100).contains(&m.version))
        .cloned()
        .collect();
    let mut migrator = sqlx::migrate::Migrator::with_migrations(ours);
    migrator.set_ignore_missing(true);
    migrator.run(&pool).await.expect("migrations");
    let seed = [
        include_str!("../../../../../deploy/local/seed/01_facts.sql"),
        include_str!("../../../../../deploy/local/seed/02_vector_store.sql"),
    ];
    let mut conn = pool.acquire().await.expect("conn");
    sqlx::query("SELECT pg_advisory_lock(20260)")
        .execute(&mut *conn)
        .await
        .expect("lock");
    // Roles are shared by every database on the server, and the advisory lock above is per
    // database, so test runs against two databases can race on the role statements ("tuple
    // concurrently updated"). Retry briefly.
    for attempt in 1..=5 {
        match seed_roles(&mut conn, &seed).await {
            Ok(()) => break,
            Err(e) if attempt < 5 => {
                eprintln!("seed attempt {attempt} failed, retrying: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(200 * attempt)).await;
            }
            Err(e) => panic!("seed: {e}"),
        }
    }
    sqlx::query("SELECT pg_advisory_unlock(20260)")
        .execute(&mut *conn)
        .await
        .expect("unlock");
    pool
}

async fn seed_roles(conn: &mut sqlx::PgConnection, seed: &[&'static str]) -> Result<(), sqlx::Error> {
    for &sql in seed {
        sqlx::raw_sql(sql).execute(&mut *conn).await?;
    }
    for role in ["mw_sql_reader", "mw_vector_reader", "mw_vector_writer"] {
        let q = format!("ALTER ROLE {role} PASSWORD '{READER_PASSWORD}'");
        sqlx::raw_sql(sqlx::AssertSqlSafe(q)).execute(&mut *conn).await?;
    }
    Ok(())
}

fn config(app: &str, dir: &std::path::Path, secret: &std::path::Path) -> Config {
    let toml = format!(
        r#"
listen = "127.0.0.1:0"
database_url = "file:{secret}"
artifacts_dir = "{dir}"
staging_dir = "{dir}"
console_dir = "{dir}"
connection_secrets_dir = "{dir}"
dev_insecure_cookies = true
dev_fixture_providers = true
experimental_sqlserver = true
[oidc]
issuer = "http://localhost:9090"
client_id = "test"
[[origins]]
host = "console.localhost"
kind = "management"
public_url = "http://console.localhost:8080"
[[origins]]
host = "app.localhost"
kind = "app"
app = "{app}"
public_url = "http://app.localhost:8080"
"#,
        secret = secret.display(),
        dir = dir.display(),
    );
    let mut c: Config = toml::from_str(&toml).expect("test config");
    c.limits.min_free_disk_bytes = 1;
    c
}

/// Build the session the access crate would attach, from `x-test-principal`.
async fn inject(mut req: Request, next: Next) -> Response {
    let ctx = req.extensions().get::<RequestCtx>().cloned();
    let principal = req
        .headers()
        .get("x-test-principal")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<Uuid>().ok());
    let operator = req.headers().contains_key("x-test-operator");
    let session = match (ctx, principal) {
        (Some(ctx), Some(id)) => Some(Session {
            id: Uuid::now_v7(),
            principal: Principal {
                id,
                issuer: "http://localhost:9090".into(),
                subject: id.to_string(),
                display_name: None,
                is_operator: operator,
            },
            kind: ctx.origin.kind.into(),
            app_id: ctx.origin.app.clone(),
            host: ctx.origin.host.clone(),
            csrf_token: CSRF.into(),
            auth: kernel::context::SessionAuth::Cookie,
        }),
        _ => None,
    };
    req.extensions_mut().insert(session);
    next.run(req).await
}

pub fn unique(prefix: &str) -> String {
    format!("{prefix}{}", &Uuid::new_v4().simple().to_string()[..10])
}

pub fn key() -> String {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    format!("v1.{now}.{}", Uuid::new_v4().simple())
}

/// A fresh environment. `tune` adjusts limits before the router is built.
pub async fn env(tune: impl FnOnce(&mut Limits)) -> Env {
    env_config(|c| tune(&mut c.limits)).await
}

/// A fresh environment whose whole deployment config `tune` may adjust.
pub async fn env_config(tune: impl FnOnce(&mut Config)) -> Env {
    let guard = LOCK.lock().await;
    let base = base_url();
    let db = prepare(&base).await;
    let dir = std::env::temp_dir().join(format!("mw-resources-test-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let secret = dir.join("control-url");
    std::fs::write(&secret, base.as_str()).expect("secret file");
    let app = unique("app");
    let mut cfg = config(&app, &dir, &secret);
    tune(&mut cfg);
    let kernel = Kernel {
        config: Arc::new(cfg),
        db,
    };
    let (addr, rec) = model_fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let (user, operator) = (Uuid::now_v7(), Uuid::now_v7());
    for (id, op) in [(user, false), (operator, true)] {
        sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, 'http://localhost:9090', $2, $3)")
            .bind(id)
            .bind(id.to_string())
            .bind(op)
            .execute(&kernel.db)
            .await
            .expect("principal");
    }
    sqlx::query("INSERT INTO apps (id, display_name, active_release) VALUES ($1, 'Test app', 'r1')")
        .bind(&app)
        .execute(&kernel.db)
        .await
        .expect("app");
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(user)
        .bind(&app)
        .execute(&kernel.db)
        .await
        .expect("access");
    let (routes, _handle) = resources::init(kernel.clone()).await.expect("init");
    let router = Router::new()
        .merge(routes)
        .layer(middleware::from_fn(inject))
        .layer(middleware::from_fn_with_state(kernel.clone(), resolve_origin))
        .with_state(kernel.clone());
    Env {
        kernel,
        router,
        rec,
        fixture_url: format!("http://{addr}"),
        app,
        user,
        operator,
        dir,
        base_url: base,
        _guard: guard,
    }
}

impl Env {
    pub fn db(&self) -> &PgPool {
        &self.kernel.db
    }

    /// A secret file reference holding a resource role URL.
    pub fn secret(&self, name: &str, role: Option<&str>) -> String {
        let db = self.base_url.path().to_owned();
        let url = with_db(&self.base_url, role.map(|r| (r, READER_PASSWORD)), &db);
        let path = self.dir.join(name);
        std::fs::write(&path, url).expect("secret");
        format!("file:{}", path.display())
    }

    pub fn request(
        &self,
        method: &str,
        path: &str,
        as_operator: bool,
        headers: &[(&str, &str)],
        body: Value,
    ) -> Request {
        let (host, origin, who) = if path.starts_with("/api/") {
            (
                "console.localhost",
                "http://console.localhost:8080",
                self.operator,
            )
        } else {
            ("app.localhost", "http://app.localhost:8080", self.user)
        };
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("host", host)
            .header("origin", origin)
            .header("x-csrf-token", CSRF)
            .header("x-test-principal", who.to_string())
            .header("content-type", "application/json");
        if as_operator {
            b = b.header("x-test-operator", "1");
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        b.body(body).expect("request")
    }

    pub async fn send(&self, req: Request) -> Response {
        self.router.clone().oneshot(req).await.expect("infallible")
    }

    /// Send and read a JSON (or SSE text) body.
    pub async fn call(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Value,
    ) -> (StatusCode, Value) {
        let operator = path.starts_with("/api/");
        let resp = self
            .send(self.request(method, path, operator, headers, body))
            .await;
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1 << 22).await.expect("body");
        let v = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, v)
    }

    pub async fn create_resource(&self, id: &str, kind: &str, config: Value) {
        let body = json!({ "id": id, "kind": kind, "display_name": id, "config": config });
        let (s, v) = self.call("POST", "/api/v1/admin/resources", &[], body).await;
        assert_eq!(s, StatusCode::CREATED, "create {id}: {v}");
    }

    /// App and user grants for one operation.
    pub async fn grant(&self, resource: &str, op: &str) {
        for sql in [
            "INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1, $3, $4)",
            "INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($2, $3, $4)",
        ] {
            sqlx::query(sql)
                .bind(&self.app)
                .bind(self.user)
                .bind(resource)
                .bind(op)
                .execute(self.db())
                .await
                .expect("grant");
        }
    }

    pub async fn budget(&self, token_limit: i64, cost_limit: Option<i64>, max_concurrent: i32) {
        let body = json!({ "token_limit": token_limit, "cost_limit_micros": cost_limit, "max_concurrent": max_concurrent });
        let (s, v) = self
            .call("PUT", &format!("/api/v1/admin/budgets/{}", self.app), &[], body)
            .await;
        assert_eq!(s, StatusCode::OK, "budget: {v}");
    }

    pub fn model_config(&self, dims: u32) -> Value {
        json!({
            "provider": "http_fixture",
            "endpoint": self.fixture_url,
            "generate": { "model": "fixture-gen" },
            "embed": { "model": "fixture-embed", "version": "1", "dimensions": dims },
            "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 },
        })
    }

    pub async fn op_state(&self, id: Uuid) -> Option<(String, Option<String>)> {
        sqlx::query_as("SELECT state, unresolved_reason FROM paid_operations WHERE request_id = $1")
            .bind(id)
            .fetch_optional(self.db())
            .await
            .expect("state")
    }

    /// Poll until the operation leaves `reserved`/`dispatched` (owner tasks run detached from the response).
    pub async fn wait_terminal(&self, id: Uuid) -> (String, Option<String>) {
        for _ in 0..300 {
            if let Some((s, r)) = self.op_state(id).await
                && !matches!(s.as_str(), "reserved" | "dispatched")
            {
                return (s, r);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("operation {id} did not reach a terminal state");
    }

    /// Send `req`, drop the call (the client gone) once `began` returns, and return the request
    /// row's outcome for `resource` after it leaves `started`.
    pub async fn outcome_after_drop(
        &self,
        req: Request,
        resource: &str,
        began: impl Future<Output = ()>,
    ) -> String {
        let mut call = Box::pin(self.send(req));
        tokio::select! {
            biased;
            _ = &mut call => panic!("the call answered before it was dropped"),
            () = began => {}
        }
        drop(call);
        for _ in 0..200 {
            let outcome: String =
                sqlx::query_scalar("SELECT outcome FROM resource_requests WHERE resource_id = $1")
                    .bind(resource)
                    .fetch_one(self.db())
                    .await
                    .expect("request row");
            if outcome != "started" {
                return outcome;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the request row stayed started");
    }

    /// Lock this app's budget row until the returned transaction drops, so a paid admission
    /// stops inside its reservation (after its request row committed).
    pub async fn hold_budget(&self) -> sqlx::Transaction<'static, sqlx::Postgres> {
        let mut tx = self.db().begin().await.expect("begin");
        sqlx::query("SELECT 1 FROM app_budgets WHERE app_id = $1 FOR UPDATE")
            .bind(&self.app)
            .execute(&mut *tx)
            .await
            .expect("budget lock");
        tx
    }

    /// Returns once a statement waits on a lock on the budget table (`hold_budget`).
    pub async fn reserve_waits(&self) {
        until(|| async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%app_budgets%'",
            )
            .fetch_one(self.db())
            .await
            .expect("activity")
                > 0
        })
        .await;
    }
}

/// Poll `cond` every 20 ms until it holds; panic after 3 s (a regression fails instead of hanging).
pub async fn until<F: Future<Output = bool>>(mut cond: impl FnMut() -> F) {
    for _ in 0..150 {
        if cond().await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("condition did not hold within 3 s");
}
