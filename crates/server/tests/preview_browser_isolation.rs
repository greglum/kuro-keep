//! Live Chromium verification of per-preview subdomain isolation, concurrent multi-release
//! storage/cache/asset separation, and CDP-verified sibling refusal on HTTPS Topologies 1 and 2.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{Method, StatusCode},
    middleware::{Next, from_fn, from_fn_with_state},
    response::Response,
};
use kernel::{
    Config, Kernel,
    config::Limits,
    context::{Principal, Session, SessionKind, resolve_origin},
    env::env_var,
    test_db::create_database,
};
use serde_json::{Value, json};
use sqlx::{PgPool, types::Uuid};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ProcessGroupGuard(Option<u32>);

impl ProcessGroupGuard {
    fn new(child: &tokio::process::Child) -> Self {
        Self(child.id())
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            #[cfg(unix)]
            {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &format!("-{pid}")])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            #[cfg(not(unix))]
            {
                let _ = pid;
            }
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn test_session(mut req: Request, next: Next) -> Response {
    let session = req
        .headers()
        .get("x-test-session")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let id: Uuid = v.parse().ok()?;
            Some(Session {
                id: Uuid::new_v4(),
                principal: Principal {
                    id,
                    issuer: "https://issuer.example.test".into(),
                    subject: id.to_string(),
                    display_name: None,
                    is_operator: true,
                },
                kind: SessionKind::Management,
                app_id: None,
                host: String::new(),
                csrf_token: String::new(),
            })
        });
    req.extensions_mut().insert(session);
    next.run(req).await
}

async fn send_admin(
    router: &Router,
    method: Method,
    path: &str,
    operator: Uuid,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "console.example.test")
        .header("x-test-session", operator.to_string());
    if let Some(ct) = content_type {
        b = b.header("content-type", ct);
    }
    let req = b.body(Body::from(body)).expect("admin request");
    let res = tower::ServiceExt::oneshot(router.clone(), req)
        .await
        .expect("admin response");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .expect("admin body");
    let val = serde_json::from_slice(&bytes).expect("admin json");
    (status, val)
}

const APP_JS_TEMPLATE: &str = include_str!("preview_browser/app.js");

fn pack_release(dir: &Path, app: &str, release: &str, width: u32) -> Vec<u8> {
    let build = dir.join(format!("build-{app}-{release}"));
    fs::create_dir_all(build.join("media")).expect("mkdir media");
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{width}"><rect width="{width}" height="{width}" fill="black"/></svg>"#
    );
    let html = format!(
        "<!doctype html><img id='im' src='/media/secret.svg'><script type='module' src='/_r/{release}/app.js'></script>"
    );
    let js = APP_JS_TEMPLATE.replace("__RELEASE__", release);
    fs::write(build.join("index.html"), html).expect("write index.html");
    fs::write(build.join("media/secret.svg"), svg.as_bytes()).expect("write svg");
    fs::write(build.join("app.js"), js.as_bytes()).expect("write app.js");
    let spec = dir.join(format!("spec-{app}-{release}.json"));
    fs::write(&spec, r#"{"stable_paths":["media/"]}"#).expect("write spec");
    let out = dir.join(format!("pkg-{app}-{release}.tar.gz"));
    releases::pack::pack(&build, app, release, &spec, &out).expect("pack release");
    fs::read(&out).expect("read archive")
}

struct TopoEnv {
    axum_port: u16,
    preview_host: String,
    prot_rel_a: String,
    prot_rel_b: String,
    pub_rel: String,
    frame_a_url: String,
    frame_b_url: String,
    tab_a_url: String,
    tab_b_url: String,
    pub_frame_url: String,
    sibling_frame_url: String,
    _task: AbortOnDrop,
}

async fn start_topology(
    db: &PgPool,
    base_dir: &Path,
    operator: Uuid,
    tag: &str,
    preview_host: &str,
    tls_port: u16,
) -> TopoEnv {
    let prot_a = format!("prota-{tag}");
    let prot_b = format!("protb-{tag}");
    let pub_app = format!("pub-{tag}");
    let prot_rel_a = format!("rprota-{tag}");
    let prot_rel_b = format!("rprotb-{tag}");
    let pub_rel = format!("rpub-{tag}");
    for (app, vis) in [
        (&prot_a, "protected"),
        (&prot_b, "protected"),
        (&pub_app, "public"),
    ] {
        sqlx::query("INSERT INTO apps (id, display_name, asset_visibility) VALUES ($1, $1, $2)")
            .bind(app)
            .bind(vis)
            .execute(db)
            .await
            .expect("insert app");
    }

    let root = base_dir.join(tag);
    for sub in ["artifacts", "staging", "console", "connections"] {
        fs::create_dir_all(root.join(sub)).expect("mkdir origin dir");
    }
    let mut cfg: Config = serde_json::from_value(json!({
        "listen": "127.0.0.1:0",
        "database_url": "env:MW_TEST_UNUSED",
        "artifacts_dir": root.join("artifacts"),
        "staging_dir": root.join("staging"),
        "console_dir": root.join("console"),
        "connection_secrets_dir": root.join("connections"),
        "dev_insecure_cookies": false,
        "oidc": { "issuer": "https://issuer.example.test", "client_id": "test" },
        "origins": [
            { "host": "console.example.test", "kind": "management", "public_url": format!("https://console.example.test:{tls_port}") },
            { "host": "site.example.test", "kind": "app", "app": prot_a, "public_url": format!("https://site.example.test:{tls_port}") },
            { "host": preview_host, "kind": "preview", "public_url": format!("https://{preview_host}:{tls_port}") },
        ]
    }))
    .expect("config json");
    cfg.limits = Limits {
        upload_compressed_bytes: 512 * 1024,
        upload_unpacked_bytes: 128 * 1024,
        upload_max_files: 50,
        min_free_disk_bytes: 1,
        ..Limits::default()
    };
    cfg.validate().expect("valid config");

    let kernel = Kernel {
        config: Arc::new(cfg),
        db: db.clone(),
    };
    let (routes, _handle) = releases::init(kernel.clone()).await.expect("releases init");
    let router = routes
        .bounded
        .merge(routes.upload)
        .layer(from_fn(test_session))
        .layer(from_fn_with_state(kernel.clone(), resolve_origin))
        .with_state(kernel);

    for (app, rel, width) in [
        (&prot_a, &prot_rel_a, 16u32),
        (&prot_b, &prot_rel_b, 24u32),
        (&pub_app, &pub_rel, 12u32),
    ] {
        let pkg = pack_release(&root, app, rel, width);
        let (st, v) = send_admin(
            &router,
            Method::POST,
            &format!("/api/v1/admin/apps/{app}/releases"),
            operator,
            None,
            pkg,
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "upload {app}: {v}");
    }

    let mint = |app: &str, rel: &str| {
        let router = router.clone();
        let body = json!({ "app": app, "release": rel }).to_string().into_bytes();
        async move {
            let (st, v) = send_admin(
                &router,
                Method::POST,
                "/api/v1/admin/previews",
                operator,
                Some("application/json"),
                body,
            )
            .await;
            assert_eq!(st, StatusCode::CREATED, "mint preview: {v}");
            v["url"].as_str().expect("preview url").to_owned()
        }
    };

    let frame_a_url = mint(&prot_a, &prot_rel_a).await;
    let frame_b_url = mint(&prot_b, &prot_rel_b).await;
    let tab_a_url = mint(&prot_a, &prot_rel_a).await;
    let tab_b_url = mint(&prot_b, &prot_rel_b).await;
    let pub_frame_url = mint(&pub_app, &pub_rel).await;
    let sibling_frame_url = mint(&prot_a, &prot_rel_a).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind axum");
    let axum_port = listener.local_addr().expect("axum addr").port();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    TopoEnv {
        axum_port,
        preview_host: preview_host.to_owned(),
        prot_rel_a,
        prot_rel_b,
        pub_rel,
        frame_a_url,
        frame_b_url,
        tab_a_url,
        tab_b_url,
        pub_frame_url,
        sibling_frame_url,
        _task: AbortOnDrop(task),
    }
}

const NODE_DRIVER: &str = include_str!("preview_browser/driver.mjs");

#[tokio::test]
async fn chromium_topology1_and_topology2_sibling_isolation() {
    let require_chrome = std::env::var_os("KUROKEEP_REQUIRE_CHROME").is_some()
        || std::env::var_os("KUROGATE_REQUIRE_CHROME").is_some();
    let Some(chrome_path) = std::env::var_os("CHROME_PATH").filter(|v| !v.is_empty()) else {
        if require_chrome {
            panic!("KUROKEEP_REQUIRE_CHROME is set but CHROME_PATH is unset");
        }
        eprintln!("preview_browser_isolation: skipping because CHROME_PATH is unset");
        return;
    };
    assert!(
        Path::new(&chrome_path).exists(),
        "CHROME_PATH does not exist: {chrome_path:?}"
    );

    let url = env_var("MW_TEST_DATABASE_URL", "KUROGATE_TEST_DATABASE_URL", None)
        .unwrap_or_else(|| "postgres://postgres:dev@127.0.0.1:55432/mw_preview_browser_isolation".into());
    create_database(&url, true).await;
    let db = PgPool::connect(&url).await.expect("connect test db");
    kernel::MIGRATOR.run(&db).await.expect("migrate test db");

    let operator = Uuid::new_v4();
    sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, $2, $3, true)")
        .bind(operator)
        .bind("https://issuer.example.test")
        .bind(operator.to_string())
        .execute(&db)
        .await
        .expect("insert operator");

    let tmp = TempDir::new("kg-prev-browser");
    let cert_path = tmp.path().join("cert.pem");
    let key_path = tmp.path().join("key.pem");
    let openssl = tokio::process::Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
            "-nodes", "-days", "1", "-subj", "/CN=test", "-addext",
            "subjectAltName=DNS:console.example.test,DNS:site.example.test,DNS:preview.example.test,DNS:*.preview.example.test,DNS:preview.preview-host.test,DNS:*.preview.preview-host.test",
            "-keyout", key_path.to_str().expect("key path"),
            "-out", cert_path.to_str().expect("cert path"),
        ])
        .output()
        .await
        .expect("run openssl");
    assert!(
        openssl.status.success(),
        "openssl failed: {}",
        String::from_utf8_lossy(&openssl.stderr)
    );

    let driver_path = tmp.path().join("driver.mjs");
    fs::write(&driver_path, NODE_DRIVER).expect("write node driver");
    let mut cmd = tokio::process::Command::new("node");
    cmd.arg(&driver_path)
        .arg(&cert_path)
        .arg(&key_path)
        .arg(&chrome_path)
        .arg(tmp.path())
        .env_remove("NODE_USE_SYSTEM_CA")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().expect("spawn node driver");
    let mut pg_guard = ProcessGroupGuard::new(&child);

    let stdout = child.stdout.take().expect("node stdout");
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut first_line))
        .await
        .expect("timeout waiting for node tlsPort")
        .expect("read tlsPort line");
    if n == 0 || first_line.is_empty() {
        child.stdout = Some(reader.into_inner());
        let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("timeout waiting for failed node driver")
            .expect("wait node");
        pg_guard.disarm();
        panic!(
            "node driver exited early ({:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let first_json: Value = serde_json::from_str(&first_line).expect("parse tlsPort json");
    let tls_port = first_json["tlsPort"].as_u64().expect("tlsPort u64") as u16;
    child.stdout = Some(reader.into_inner());

    let t1 = start_topology(&db, tmp.path(), operator, "t1", "preview.example.test", tls_port).await;
    let t2 = start_topology(
        &db,
        tmp.path(),
        operator,
        "t2",
        "preview.preview-host.test",
        tls_port,
    )
    .await;

    let origin_of = |url: &str| -> String {
        let rest = url.strip_prefix("https://").expect("https");
        let auth = rest.split('/').next().expect("auth");
        format!("https://{auth}")
    };

    let payload = json!({
        "tlsPort": tls_port,
        "ports": {
            "preview.example.test": t1.axum_port,
            "preview.preview-host.test": t2.axum_port,
        },
        "topos": [
            {
                "name": "topology-1-shared-site",
                "previewBaseHost": t1.preview_host,
                "protRelA": t1.prot_rel_a,
                "protRelB": t1.prot_rel_b,
                "pubRel": t1.pub_rel,
                "frameAUrl": t1.frame_a_url,
                "frameBUrl": t1.frame_b_url,
                "frameAOrigin": origin_of(&t1.frame_a_url),
                "tabAUrl": t1.tab_a_url,
                "tabBUrl": t1.tab_b_url,
                "pubFrameUrl": t1.pub_frame_url,
                "pubOrigin": origin_of(&t1.pub_frame_url),
                "siblingFrameUrl": t1.sibling_frame_url,
                "expectPublicCrossSiteCors": false,
            },
            {
                "name": "topology-2-dedicated-preview-site",
                "previewBaseHost": t2.preview_host,
                "protRelA": t2.prot_rel_a,
                "protRelB": t2.prot_rel_b,
                "pubRel": t2.pub_rel,
                "frameAUrl": t2.frame_a_url,
                "frameBUrl": t2.frame_b_url,
                "frameAOrigin": origin_of(&t2.frame_a_url),
                "tabAUrl": t2.tab_a_url,
                "tabBUrl": t2.tab_b_url,
                "pubFrameUrl": t2.pub_frame_url,
                "pubOrigin": origin_of(&t2.pub_frame_url),
                "siblingFrameUrl": t2.sibling_frame_url,
                "expectPublicCrossSiteCors": true,
            }
        ]
    });

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(format!("{payload}\n").as_bytes())
            .await
            .expect("write node config");
        stdin.flush().await.expect("flush node config");
        stdin.shutdown().await.expect("close node stdin");
    }
    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("timeout waiting for Chromium preview isolation driver")
        .expect("wait node");
    pg_guard.disarm();
    let out_str = String::from_utf8_lossy(&output.stdout);
    let err_str = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && out_str.trim() == "PASS",
        "node browser test failed (status {:?}):\nstdout: {out_str}\nstderr: {err_str}",
        output.status.code()
    );
    db.close().await;
}
