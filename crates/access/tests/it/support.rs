//! Test harness: the real access router behind the kernel origin and session layers, a real
//! PostgreSQL database and the fixture OIDC issuer on a loopback port. Each test uses its own
//! hosts, app ids and issuer port, so tests share one database without interfering; tests that
//! assert table-wide counts use `env_isolated()` for a dedicated database.

#![allow(dead_code)]

#[path = "../../../fixtures/src/oidc.rs"]
mod oidc_fixture;

use std::sync::{Arc, OnceLock};

use axum::{
    Router,
    body::Body,
    http::{Method, Request, header},
    middleware::from_fn_with_state,
};
use kernel::{Config, Kernel, context::resolve_origin};
use serde_json::Value;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

pub const DEFAULT_DB: &str = "postgres://postgres:dev@127.0.0.1:55432/mw_access";

static KEY: OnceLock<aws_lc_rs::rsa::KeyPair> = OnceLock::new();

pub struct Env {
    pub kernel: Kernel,
    pub router: Router,
    pub http: reqwest::Client,
    pub issuer: String,
    pub mgmt: String,
    pub app_host: String,
    /// An app origin for the same app with login left unset (off).
    pub closed_host: String,
    pub app_id: String,
    pub suffix: String,
}

pub struct Resp {
    pub status: u16,
    pub location: Option<String>,
    pub cookies: Vec<String>,
    pub body: Value,
}

impl Resp {
    /// The `name=value` pair of a cookie this response set.
    pub fn cookie(&self, name: &str) -> Option<String> {
        self.cookies
            .iter()
            .find(|c| c.starts_with(&format!("{name}=")))
            .cloned()
    }

    pub fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or("")
    }
}

fn base_db_url() -> String {
    std::env::var("MW_TEST_DATABASE_URL").unwrap_or_else(|_| DEFAULT_DB.into())
}

async fn connect_and_migrate(url: &str) -> sqlx::PgPool {
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(url)
        .await
        .expect("connect");
    kernel::MIGRATOR.run(&pool).await.expect("migrations");
    pool
}

/// Make sure the test database exists and is migrated, then return a pool for it.
async fn database() -> sqlx::PgPool {
    let url = base_db_url();
    kernel::test_db::create_database(&url, false).await;
    connect_and_migrate(&url).await
}

/// Create and migrate a dedicated database for tests that inspect table-wide counts.
async fn isolated_database(suffix: &str) -> sqlx::PgPool {
    let server_url = base_db_url();
    let url =
        kernel::test_db::create_isolated_database(&server_url, &format!("mw_access_iso_{suffix}")).await;
    connect_and_migrate(&url).await
}

pub async fn env() -> Env {
    build_env(None, false).await
}

pub async fn env_isolated() -> Env {
    build_env(None, true).await
}

pub async fn env_with_groups_claim(groups_claim: Option<&str>) -> Env {
    build_env(groups_claim, false).await
}

async fn build_env(groups_claim: Option<&str>, isolated: bool) -> Env {
    let suffix = format!("t{:08x}", rand::random::<u32>());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let issuer = format!("http://127.0.0.1:{}", listener.local_addr().expect("addr").port());
    let mgmt = format!("console-{suffix}.localhost");
    let app_host = format!("{suffix}.localhost");
    let closed_host = format!("closed-{suffix}.localhost");
    let secret = format!("secret-{suffix}");
    let secret_path = std::env::temp_dir().join(format!("mw-access-{suffix}.secret"));
    std::fs::write(&secret_path, &secret).expect("write secret");
    let fixture = oidc_fixture::IssuerConfig {
        issuer: issuer.clone(),
        client_id: "middleware-test".into(),
        client_secret: secret,
        redirects: vec![
            format!("http://{mgmt}/auth/callback"),
            format!("http://{app_host}/_mw/auth/callback"),
        ],
        subjects: vec!["operator-1".into(), "user-1".into(), "user-2".into()],
    };
    let key = KEY.get_or_init(|| oidc_fixture::generate_key().expect("key"));
    let issuer_router = oidc_fixture::router(fixture, key).expect("fixture");
    tokio::spawn(async move { axum::serve(listener, issuer_router).await });

    let toml = format!(
        r#"
        listen = "127.0.0.1:0"
        database_url = "env:MW_TEST_UNUSED"
        artifacts_dir = "/nonexistent/artifacts"
        staging_dir = "/nonexistent/staging"
        console_dir = "/nonexistent/console"
        dev_insecure_cookies = true
        bootstrap_operators = [{{ issuer = "{issuer}", subject = "operator-1" }}]
        [oidc]
        issuer = "{issuer}"
        client_id = "middleware-test"
        client_secret = "file:{secret}"
        {groups_line}
        [[origins]]
        host = "{mgmt}"
        kind = "management"
        public_url = "http://{mgmt}"
        [[origins]]
        host = "{app_host}"
        kind = "app"
        app = "{suffix}"
        public_url = "http://{app_host}"
        login = true
        [[origins]]
        host = "{closed_host}"
        kind = "app"
        app = "{suffix}"
        public_url = "http://{closed_host}"
        "#,
        secret = secret_path.display(),
        groups_line = groups_claim
            .map(|c| format!("groups_claim = \"{c}\""))
            .unwrap_or_default(),
    );
    let config: Config = toml::from_str(&toml).expect("config");
    config.validate().expect("valid config");
    let db = if isolated {
        isolated_database(&suffix).await
    } else {
        database().await
    };
    let kernel = Kernel {
        config: Arc::new(config),
        db,
    };
    let routes = access::init(kernel.clone()).await.expect("access init");
    let router = Router::new()
        .merge(routes)
        .layer(from_fn_with_state(
            access::SessionState::new(kernel.clone()),
            access::session_layer,
        ))
        .layer(from_fn_with_state(kernel.clone(), resolve_origin))
        .with_state(kernel.clone());
    #[allow(clippy::disallowed_methods)]
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    Env {
        kernel,
        router,
        http,
        issuer,
        mgmt,
        app_host,
        closed_host,
        app_id: suffix.clone(),
        suffix,
    }
}

impl Env {
    /// Send one request through the middleware router with the given `Host`, from a fresh
    /// client address each time so the sign-in rate limit does not couple unrelated steps.
    pub async fn send(
        &self,
        method: Method,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Resp {
        let peer = std::net::IpAddr::from(rand::random::<[u8; 16]>());
        self.send_from(peer, method, host, path, headers, body).await
    }

    /// Send one request from a chosen client address.
    pub async fn send_from(
        &self,
        peer: std::net::IpAddr,
        method: Method,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Resp {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, host)
            .extension(axum::extract::ConnectInfo(std::net::SocketAddr::new(peer, 40000)));
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let req = match body {
            Some(b) => req
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .expect("request");
        let res = self.router.clone().oneshot(req).await.expect("response");
        let status = res.status().as_u16();
        let location = res
            .headers()
            .get(header::LOCATION)
            .map(|v| v.to_str().expect("ascii").to_owned());
        let cookies = res
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok()?.split(';').next().map(str::to_owned))
            .collect();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body");
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Resp {
            status,
            location,
            cookies,
            body,
        }
    }

    pub async fn get(&self, host: &str, path: &str, cookie: &str) -> Resp {
        self.send(Method::GET, host, path, &[("cookie", cookie)], None)
            .await
    }

    /// A mutation with a correct CSRF token and `Origin` for `host`.
    pub async fn mutate(&self, method: Method, host: &str, path: &str, login: &Login, body: Value) -> Resp {
        let origin = format!("http://{host}");
        let headers = [
            ("cookie", login.cookie.as_str()),
            ("x-csrf-token", login.csrf.as_str()),
            ("origin", origin.as_str()),
        ];
        self.send(method, host, path, &headers, Some(body)).await
    }

    /// Start a login: returns the issuer authorize URL and the browser-binding cookie pair.
    pub async fn start(&self, host: &str) -> (String, String) {
        let path = if host == self.mgmt {
            "/auth/login?return_to=/home"
        } else {
            "/_mw/auth/login?return_to=/home"
        };
        let r = self.send(Method::GET, host, path, &[], None).await;
        assert_eq!(r.status, 302, "login redirects to the issuer");
        let binding = r.cookie("mw_login").expect("binding cookie");
        (r.location.expect("authorize url"), binding)
    }

    /// Act as the browser at the issuer: returns the callback path and query.
    pub async fn authorize(&self, authorize_url: &str, subject: &str) -> String {
        let r = self
            .http
            .get(format!("{authorize_url}&login_hint={subject}"))
            .send()
            .await
            .expect("authorize");
        assert!(r.status().is_redirection(), "issuer approves");
        let location = r.headers()[header::LOCATION].to_str().expect("ascii").to_owned();
        let url = url::Url::parse(&location).expect("callback url");
        format!("{}?{}", url.path(), url.query().unwrap_or_default())
    }

    pub async fn finish(&self, host: &str, callback: &str, binding: Option<&str>) -> Resp {
        let headers: Vec<(&str, &str)> = binding.map(|b| ("cookie", b)).into_iter().collect();
        self.send(Method::GET, host, callback, &headers, None).await
    }

    /// Full login on `host` as `subject`.
    pub async fn login(&self, host: &str, subject: &str) -> Login {
        let (url, binding) = self.start(host).await;
        let callback = self.authorize(&url, subject).await;
        let r = self.finish(host, &callback, Some(&binding)).await;
        assert_eq!(r.status, 302, "callback succeeds: {:?}", r.body);
        let cookie = r.cookie("mw_session").expect("session cookie");
        let csrf = if host == self.mgmt {
            let me = self.get(host, "/api/v1/me", &cookie).await;
            me.body["csrf_token"].as_str().expect("csrf").to_owned()
        } else {
            sqlx::query_scalar("SELECT csrf_token FROM sessions WHERE token_hash = $1")
                .bind(kernel::sha256_hex(cookie.trim_start_matches("mw_session=")))
                .fetch_one(&self.kernel.db)
                .await
                .expect("session row")
        };
        Login { cookie, csrf }
    }
}

pub struct Login {
    pub cookie: String,
    pub csrf: String,
}

/// Replace one query parameter's value in an absolute URL or a path-and-query string.
pub fn with_param(target: &str, name: &str, value: &str) -> String {
    let relative = target.starts_with('/');
    let mut url = url::Url::parse(&if relative {
        format!("http://x{target}")
    } else {
        target.to_owned()
    })
    .expect("url");
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            (
                k.to_string(),
                if k == name {
                    value.to_owned()
                } else {
                    v.into_owned()
                },
            )
        })
        .collect();
    url.query_pairs_mut().clear().extend_pairs(pairs);
    if relative {
        format!("{}?{}", url.path(), url.query().unwrap_or_default())
    } else {
        url.into()
    }
}
