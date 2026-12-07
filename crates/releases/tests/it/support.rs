//! Test harness: a fresh migrated database per fixture, a kernel with small limits, a
//! test-only session layer (header `x-test-session: <kind>:<principal>:<app>`), archives built
//! with the real packer, and raw tar entries for malicious uploads.

#![allow(dead_code, clippy::unwrap_used)]

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderMap, StatusCode},
    middleware::{Next, from_fn, from_fn_with_state},
    response::Response,
};
use http_body_util::BodyExt;
use kernel::{
    Config, Kernel,
    config::{Limits, OidcConfig, OriginConfig, OriginKind},
    context::{Principal, Session, SessionKind, resolve_origin},
};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

pub const CONSOLE: &str = "console.test";
pub const PREVIEW: &str = "preview.test";

/// Process-wide reader/writer lock so `disk_full` can lower `RLIMIT_FSIZE` without racing
/// concurrent fixtures writing files in the same integration test binary. Because
/// `tokio::sync::RwLock` is write-preferring, a test must not hold two `Env` guards at once.
static FSIZE_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

pub struct Env {
    pub kernel: Kernel,
    pub router: Router,
    pub handle: releases::Handle,
    pub operator: Uuid,
    _dir: tempfile::TempDir,
    _fsize_guard: Option<tokio::sync::RwLockReadGuard<'static, ()>>,
}

pub fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", &Uuid::new_v4().simple().to_string()[..10])
}

pub fn app_host(app: &str) -> String {
    format!("{app}.test")
}

/// A kernel and router with `apps` registered as `(id, asset_visibility)`.
pub async fn env(apps: &[(&str, &str)]) -> Env {
    env_with(apps, |_| {}).await
}

/// As `env`, with `tune` applied to the test limits.
pub async fn env_with(apps: &[(&str, &str)], tune: impl FnOnce(&mut Limits)) -> Env {
    let fsize_guard = FSIZE_LOCK.read().await;
    build_env(apps, tune, Some(fsize_guard)).await
}

/// Exclusive fixture for tests that mutate process-wide limits (`RLIMIT_FSIZE`).
pub async fn env_exclusive(apps: &[(&str, &str)]) -> (Env, tokio::sync::RwLockWriteGuard<'static, ()>) {
    let fsize_guard = FSIZE_LOCK.write().await;
    (build_env(apps, |_| {}, None).await, fsize_guard)
}

async fn build_env(
    apps: &[(&str, &str)],
    tune: impl FnOnce(&mut Limits),
    fsize_guard: Option<tokio::sync::RwLockReadGuard<'static, ()>>,
) -> Env {
    // A fixture's startup recovery scans all staged uploads in its control database.
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_releases".into());
    let database =
        kernel::test_db::create_isolated_database(&base, &format!("mw_release_{}", Uuid::new_v4().simple()))
            .await;
    let db = sqlx::PgPool::connect(&database).await.unwrap();
    kernel::MIGRATOR.run(&db).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let database_secret = dir.path().join("control-url");
    std::fs::write(&database_secret, &database).unwrap();
    let mut origins = vec![
        origin(CONSOLE, OriginKind::Management, None),
        origin(PREVIEW, OriginKind::Preview, None),
    ];
    for (app, _) in apps {
        origins.push(origin(&app_host(app), OriginKind::App, Some(app)));
    }
    let mut limits = Limits {
        upload_compressed_bytes: 512 * 1024,
        upload_unpacked_bytes: 128 * 1024,
        upload_max_files: 50,
        min_free_disk_bytes: 1,
        ..Limits::default()
    };
    tune(&mut limits);
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        database_url: format!("file:{}", database_secret.display()).try_into().unwrap(),
        artifacts_dir: dir.path().join("artifacts"),
        staging_dir: dir.path().join("staging"),
        console_dir: dir.path().join("console"),
        console_base_path: "/".into(),
        connection_secrets_dir: dir.path().join("connections"),
        origins,
        trusted_proxies: vec![],
        oidc: OidcConfig {
            issuer: "https://issuer.test".into(),
            client_id: "test".into(),
            client_secret: None,
            scopes: vec!["openid".into()],
            end_session_endpoint: None,
            groups_claim: None,
        },
        dev_insecure_cookies: false,
        dev_fixture_providers: false,
        experimental_sqlserver: false,
        limits,
        bootstrap_operators: vec![],
        telemetry: kernel::config::TelemetryConfig::default(),
    };
    let operator = Uuid::new_v4();
    sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, 'test', $2, true)")
        .bind(operator)
        .bind(operator.to_string())
        .execute(&db)
        .await
        .unwrap();
    for (app, visibility) in apps {
        sqlx::query("INSERT INTO apps (id, display_name, asset_visibility) VALUES ($1, $1, $2)")
            .bind(app)
            .bind(visibility)
            .execute(&db)
            .await
            .unwrap();
    }
    let kernel = Kernel {
        config: Arc::new(config),
        db,
    };
    let (router, handle) = serve(&kernel).await;
    Env {
        kernel,
        router,
        handle,
        operator,
        _dir: dir,
        _fsize_guard: fsize_guard,
    }
}

async fn serve(kernel: &Kernel) -> (Router, releases::Handle) {
    let (routes, handle) = releases::init(kernel.clone()).await.expect("releases init");
    let router = routes
        .bounded
        .merge(routes.upload)
        .layer(from_fn(test_session))
        .layer(from_fn_with_state(kernel.clone(), resolve_origin))
        .with_state(kernel.clone());
    (router, handle)
}

fn origin(host: &str, kind: OriginKind, app: Option<&str>) -> OriginConfig {
    OriginConfig {
        host: host.into(),
        kind,
        app: app.map(Into::into),
        public_url: format!("https://{host}"),
        login: None,
    }
}

async fn test_session(mut req: Request, next: Next) -> Response {
    let session = req
        .headers()
        .get("x-test-session")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let mut p = v.split(':');
            let kind = match p.next()? {
                "management" => SessionKind::Management,
                "app" => SessionKind::App,
                _ => SessionKind::Preview,
            };
            let id: Uuid = p.next()?.parse().ok()?;
            let app = p.next().filter(|a| !a.is_empty()).map(str::to_owned);
            Some(Session {
                id: Uuid::new_v4(),
                principal: Principal {
                    id,
                    issuer: "test".into(),
                    subject: id.to_string(),
                    display_name: None,
                    is_operator: true,
                },
                kind,
                app_id: app,
                host: String::new(),
                csrf_token: String::new(),
                auth: kernel::context::SessionAuth::Cookie,
            })
        });
    req.extensions_mut().insert(session);
    next.run(req).await
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Reply {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }
    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).map(|v| v.to_str().unwrap()).unwrap_or("")
    }
}

impl Env {
    /// Restart the server with the console mounted at `base`.
    pub async fn mount_console(&mut self, base: &str) {
        Arc::make_mut(&mut self.kernel.config).console_base_path = base.into();
        (self.router, self.handle) = serve(&self.kernel).await;
    }

    pub async fn send(
        &self,
        method: &str,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Reply {
        self.send_body(method, host, path, headers, Body::from(body))
            .await
    }

    pub async fn send_raw(&self, method: &str, host: &str, path: &str, headers: &[(&str, &str)]) -> Response {
        // Built from parts so origin-form paths such as `//evil.com/` stay paths.
        let uri = axum::http::Uri::builder()
            .path_and_query(path)
            .build()
            .expect("valid uri");
        let mut b = Request::builder().method(method).uri(uri).header("host", host);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        self.router
            .clone()
            .oneshot(b.body(Body::empty()).expect("request"))
            .await
            .expect("router response")
    }

    pub async fn send_body(
        &self,
        method: &str,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Body,
    ) -> Reply {
        // Built from parts so origin-form paths such as `//evil.com/` stay paths.
        let uri = axum::http::Uri::builder().path_and_query(path).build().unwrap();
        let mut b = Request::builder().method(method).uri(uri).header("host", host);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let res = self.router.clone().oneshot(b.body(body).unwrap()).await.unwrap();
        let (parts, body) = res.into_parts();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: body.collect().await.unwrap().to_bytes(),
        }
    }

    pub async fn get(&self, host: &str, path: &str) -> Reply {
        self.send("GET", host, path, &[], vec![]).await
    }

    fn admin_session(&self) -> String {
        format!("management:{}:", self.operator)
    }

    pub async fn upload(&self, app: &str, archive: Vec<u8>) -> Reply {
        let s = self.admin_session();
        let path = format!("/api/v1/admin/apps/{app}/releases");
        self.send("POST", CONSOLE, &path, &[("x-test-session", &s)], archive)
            .await
    }

    /// An upload whose body the test streams.
    pub async fn upload_body(&self, app: &str, body: Body) -> Reply {
        let s = self.admin_session();
        let path = format!("/api/v1/admin/apps/{app}/releases");
        self.send_body("POST", CONSOLE, &path, &[("x-test-session", &s)], body)
            .await
    }

    pub async fn activate(&self, app: &str, release: &str, expected: i64) -> Reply {
        let s = self.admin_session();
        let body = serde_json::json!({"release": release, "expected_version": expected});
        let path = format!("/api/v1/admin/apps/{app}/activate");
        let headers = [
            ("x-test-session", s.as_str()),
            ("content-type", "application/json"),
        ];
        self.send("POST", CONSOLE, &path, &headers, body.to_string().into_bytes())
            .await
    }

    pub async fn retire(&self, app: &str, release: &str) -> Reply {
        let s = self.admin_session();
        let path = format!("/api/v1/admin/apps/{app}/releases/{release}/retire");
        self.send("POST", CONSOLE, &path, &[("x-test-session", &s)], vec![])
            .await
    }

    /// The release list route's first page.
    pub async fn releases(&self, app: &str) -> serde_json::Value {
        let s = self.admin_session();
        let path = format!("/api/v1/admin/apps/{app}/releases");
        let r = self
            .send("GET", CONSOLE, &path, &[("x-test-session", &s)], vec![])
            .await;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
        r.json()
    }

    pub async fn active_release(&self, app: &str) -> Option<String> {
        sqlx::query_scalar("SELECT active_release FROM apps WHERE id = $1")
            .bind(app)
            .fetch_one(&self.kernel.db)
            .await
            .unwrap()
    }
}

/// A valid release archive built by the real packer.
pub fn release(app: &str, release: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let build = dir.path().join("build");
    for (path, data) in files {
        let p = build.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }
    let spec = dir.path().join("spec.json");
    let routing = serde_json::json!({
        "routing": {"trailing_slash": "redirect_strip", "spa_fallback": "index.html"},
        "stable_paths": ["media/"],
    });
    std::fs::write(&spec, routing.to_string()).unwrap();
    let out = dir.path().join("release.tar.gz");
    releases::pack::pack(&build, app, release, &spec, &out).unwrap();
    std::fs::read(out).unwrap()
}

pub fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// A manifest for `index.html` only, with an optional wrong digest.
pub fn manifest_json(app: &str, release: &str, index: &[u8], digest: Option<&str>) -> Vec<u8> {
    let sha = digest.map_or_else(|| sha(index), str::to_owned);
    serde_json::json!({
        "schema": 1, "app": app, "release": release, "base": format!("/_r/{release}/"),
        "entry": "index.html",
        "files": {"index.html": {"sha256": sha, "size": index.len()}},
    })
    .to_string()
    .into_bytes()
}

pub enum Raw<'a> {
    File(&'a [u8], &'a [u8]),
    Symlink(&'a [u8], &'a str),
    /// A GNU long-name (`L`) record carrying `data` as the next entry's name.
    LongName(&'a [u8]),
}

/// A tar with raw header names, so traversal and duplicate entries can be expressed.
pub fn raw_tar(entries: &[Raw<'_>], gzip: bool) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for e in entries {
        let mut h = tar::Header::new_gnu();
        let (name, data): (&[u8], &[u8]) = match e {
            Raw::File(n, d) => {
                h.set_entry_type(tar::EntryType::Regular);
                (n, d)
            }
            Raw::LongName(d) => {
                h.set_entry_type(tar::EntryType::GNULongName);
                (b"././@LongLink", d)
            }
            Raw::Symlink(n, target) => {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_link_name(target).unwrap();
                (n, &[])
            }
        };
        h.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name);
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append(&h, data).unwrap();
    }
    let bytes = b.into_inner().unwrap();
    if !gzip {
        return bytes;
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut gz, &bytes).unwrap();
    gz.finish().unwrap()
}
