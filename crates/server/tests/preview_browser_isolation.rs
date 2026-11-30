//! Live Chromium verification of per-preview subdomain isolation, concurrent multi-release
//! storage/cache/asset separation, local HTTP *.localhost framing, and CDP-verified sibling refusal.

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
    env::env_var_chain,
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
    host: &str,
    path: &str,
    operator: Uuid,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host)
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
    console_csp: String,
    sibling_expected_release: String,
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

struct TopoSpec<'a> {
    tag: &'a str,
    scheme: &'a str,
    console_host: &'a str,
    app_host: &'a str,
    preview_host: &'a str,
    port: u16,
    dev_insecure: bool,
    multi_app: bool,
}

async fn setup_router(db: &PgPool, root: &Path, s: TopoSpec<'_>) -> (Router, String, String, String, String) {
    let prot_a = format!("prota-{}", s.tag);
    let prot_b = format!("protb-{}", s.tag);
    let pub_app = format!("pub-{}", s.tag);
    let prot_rel_a = format!("rprota-{}", s.tag);
    let prot_rel_b = format!("rprotb-{}", s.tag);
    let pub_rel = format!("rpub-{}", s.tag);
    let mut apps = vec![(&prot_a, "protected")];
    if s.multi_app {
        apps.push((&prot_b, "protected"));
        apps.push((&pub_app, "public"));
    }
    for (app, vis) in apps {
        sqlx::query("INSERT INTO apps (id, display_name, asset_visibility) VALUES ($1, $1, $2)")
            .bind(app)
            .bind(vis)
            .execute(db)
            .await
            .expect("insert app");
    }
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
        "dev_insecure_cookies": s.dev_insecure,
        "oidc": { "issuer": format!("{}://issuer.localhost", s.scheme), "client_id": "test" },
        "origins": [
            { "host": s.console_host, "kind": "management", "public_url": format!("{}://{}:{}", s.scheme, s.console_host, s.port) },
            { "host": s.app_host, "kind": "app", "app": prot_a, "public_url": format!("{}://{}:{}", s.scheme, s.app_host, s.port) },
            { "host": s.preview_host, "kind": "preview", "public_url": format!("{}://{}:{}", s.scheme, s.preview_host, s.port) },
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
    let console_csp = releases::headers::management_csp(&cfg);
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
    (router, console_csp, prot_rel_a, prot_rel_b, pub_rel)
}

async fn start_topology(
    db: &PgPool,
    base_dir: &Path,
    operator: Uuid,
    tag: &str,
    preview_host: &str,
    tls_port: u16,
) -> TopoEnv {
    let root = base_dir.join(tag);
    let (router, console_csp, prot_rel_a, prot_rel_b, pub_rel) = setup_router(
        db,
        &root,
        TopoSpec {
            tag,
            scheme: "https",
            console_host: "console.example.test",
            app_host: "site.example.test",
            preview_host,
            port: tls_port,
            dev_insecure: false,
            multi_app: true,
        },
    )
    .await;
    let prot_a = format!("prota-{tag}");
    let prot_b = format!("protb-{tag}");
    let pub_app = format!("pub-{tag}");
    for (app, rel, width) in [
        (&prot_a, &prot_rel_a, 16u32),
        (&prot_b, &prot_rel_b, 24u32),
        (&pub_app, &pub_rel, 12u32),
    ] {
        let pkg = pack_release(&root, app, rel, width);
        let (st, v) = send_admin(
            &router,
            Method::POST,
            "console.example.test",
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
                "console.example.test",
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
        console_csp,
        sibling_expected_release: format!("{prot_a}@{prot_rel_a}"),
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

    let url = env_var_chain(&[
        "MW_TEST_DATABASE_URL",
        "KUROKEEP_TEST_DATABASE_URL",
        "KUROGATE_TEST_DATABASE_URL",
    ])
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
    let mut openssl_cmd = tokio::process::Command::new("openssl");
    openssl_cmd
        .args([
            "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
            "-nodes", "-days", "1", "-subj", "/CN=test", "-addext",
            "subjectAltName=DNS:console.example.test,DNS:site.example.test,DNS:preview.example.test,DNS:*.preview.example.test,DNS:preview.preview-host.test,DNS:*.preview.preview-host.test",
            "-keyout", key_path.to_str().expect("key path"),
            "-out", cert_path.to_str().expect("cert path"),
        ])
        .kill_on_drop(true);
    let openssl = tokio::time::timeout(Duration::from_secs(10), openssl_cmd.output())
        .await
        .expect("timeout waiting for openssl")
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
        .expect("timeout waiting for node ports")
        .expect("read ports line");
    if n == 0 || first_line.is_empty() {
        child.stdout = Some(reader.into_inner());
        let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("timeout waiting for failed node driver")
            .expect("wait node");
        panic!(
            "node driver exited early ({:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let ports_json: Value = serde_json::from_str(&first_line).expect("parse ports json");
    let tls_port = ports_json["tlsPort"].as_u64().expect("tlsPort u64") as u16;
    let http_port = ports_json["httpPort"].as_u64().expect("httpPort u64") as u16;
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

    let loc_root = tmp.path().join("loc");
    let (loc_router, loc_csp, loc_rel, _, _) = setup_router(
        &db,
        &loc_root,
        TopoSpec {
            tag: "loc",
            scheme: "http",
            console_host: "console.localhost",
            app_host: "app.localhost",
            preview_host: "preview.localhost",
            port: http_port,
            dev_insecure: true,
            multi_app: false,
        },
    )
    .await;
    let loc_app = "prota-loc";
    let loc_pkg = pack_release(&loc_root, loc_app, &loc_rel, 16);
    let (st, v) = send_admin(
        &loc_router,
        Method::POST,
        "console.localhost",
        &format!("/api/v1/admin/apps/{loc_app}/releases"),
        operator,
        None,
        loc_pkg,
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "upload local: {v}");
    let (st, lv) = send_admin(
        &loc_router,
        Method::POST,
        "console.localhost",
        "/api/v1/admin/previews",
        operator,
        Some("application/json"),
        json!({ "app": loc_app, "release": loc_rel })
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "mint local: {lv}");
    let loc_frame_url = lv["url"].as_str().expect("local url").to_owned();
    let loc_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind local");
    let loc_axum_port = loc_listener.local_addr().expect("local addr").port();
    let _loc_task = AbortOnDrop(tokio::spawn(async move {
        let _ = axum::serve(loc_listener, loc_router).await;
    }));

    let origin_of = |url: &str| -> String {
        let (scheme, rest) = url.split_once("://").expect("scheme");
        let auth = rest.split('/').next().expect("auth");
        format!("{scheme}://{auth}")
    };
    let topo_json = |t: &TopoEnv, name: &str, cors: bool| {
        json!({
            "name": name, "previewBaseHost": t.preview_host, "consoleCsp": t.console_csp,
            "siblingExpectedRelease": t.sibling_expected_release,
            "protRelA": t.prot_rel_a, "protRelB": t.prot_rel_b, "pubRel": t.pub_rel,
            "frameAUrl": t.frame_a_url, "frameBUrl": t.frame_b_url,
            "frameAOrigin": origin_of(&t.frame_a_url),
            "tabAUrl": t.tab_a_url, "tabBUrl": t.tab_b_url,
            "pubFrameUrl": t.pub_frame_url, "pubOrigin": origin_of(&t.pub_frame_url),
            "siblingFrameUrl": t.sibling_frame_url, "expectPublicCrossSiteCors": cors,
        })
    };

    let payload = json!({
        "tlsPort": tls_port,
        "httpPort": http_port,
        "ports": {
            "preview.example.test": t1.axum_port,
            "preview.preview-host.test": t2.axum_port,
            "preview.localhost": loc_axum_port,
        },
        "topos": [
            topo_json(&t1, "topology-1-shared-site", false),
            topo_json(&t2, "topology-2-dedicated-preview-site", true),
        ],
        "localHttp": {
            "consoleCsp": loc_csp,
            "frameUrl": loc_frame_url,
            "rel": loc_rel,
        }
    });

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(format!("{payload}\n").as_bytes())
            .await
            .expect("write cfg");
        stdin.flush().await.expect("flush cfg");
        stdin.shutdown().await.expect("close stdin");
    }
    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("timeout waiting for Chromium preview isolation driver")
        .expect("wait node");
    let out_str = String::from_utf8_lossy(&output.stdout);
    let err_str = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && out_str.trim() == "PASS",
        "node browser test failed (status {:?}):\nstdout: {out_str}\nstderr: {err_str}",
        output.status.code()
    );
    pg_guard.disarm();
    db.close().await;
}
