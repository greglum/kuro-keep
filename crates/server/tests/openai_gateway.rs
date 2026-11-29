//! Full-stack integration tests for virtual API keys (`/api/v1/admin/api-keys*`)
//! and OpenAI-compatible gateway routes (`/v1/models`, `/v1/chat/completions`, `/v1/embeddings`).

#[allow(dead_code)]
#[path = "../../fixtures/src/model.rs"]
mod model_fixture;
#[path = "../../fixtures/src/serve.rs"]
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

const DEFAULT_DB: &str = "postgres://postgres:dev@127.0.0.1:55432/mw_openai_gateway";
const CSRF: &str = "test-csrf-token";

struct Harness {
    db: PgPool,
    router: Router,
    mgmt_host: String,
    app_a: String,
    app_a_host: String,
    app_b_host: String,
    preview_host: String,
    user_id: Uuid,
    op_cookie: String,
    model_id: String,
    hidden_model_id: String,
}

async fn setup() -> Harness {
    let url = std::env::var("MW_TEST_DATABASE_URL").unwrap_or_else(|_| DEFAULT_DB.into());
    kernel::test_db::create_database(&url, false).await;
    let db = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("connect test db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    let tag = &Uuid::new_v4().simple().to_string()[..10];
    let dir = std::env::temp_dir().join(format!("kg-openai-test-{tag}"));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let secret = dir.join("control-url");
    std::fs::write(&secret, &url).expect("write control secret");

    let mgmt_host = format!("console-{tag}.localhost");
    let app_a = format!("appa-{tag}");
    let app_b = format!("appb-{tag}");
    let app_a_host = format!("{app_a}.localhost");
    let app_b_host = format!("{app_b}.localhost");
    let preview_host = format!("preview-{tag}.localhost");

    let mut cfg: Config = serde_json::from_value(json!({
        "listen": "127.0.0.1:0",
        "database_url": format!("file:{}", secret.display()),
        "artifacts_dir": dir,
        "staging_dir": dir,
        "console_dir": dir,
        "connection_secrets_dir": dir,
        "dev_insecure_cookies": true,
        "dev_fixture_providers": true,
        "oidc": { "issuer": "http://localhost:9090", "client_id": "test" },
        "origins": [
            { "host": mgmt_host, "kind": "management", "public_url": format!("http://{mgmt_host}") },
            { "host": app_a_host, "kind": "app", "app": app_a, "public_url": format!("http://{app_a_host}") },
            { "host": app_b_host, "kind": "app", "app": app_b, "public_url": format!("http://{app_b_host}") },
            { "host": preview_host, "kind": "preview", "public_url": format!("http://{preview_host}") }
        ]
    }))
    .expect("test config");
    cfg.limits.min_free_disk_bytes = 1;
    cfg.validate().expect("valid config");

    let kernel = Kernel {
        config: Arc::new(cfg),
        db: db.clone(),
    };
    let access_routes = access::init(kernel.clone()).await.expect("access init");
    let (resource_routes, _res_handle) = resources::init(kernel.clone()).await.expect("resources init");
    let (releases_routes, _handle) = releases::init(kernel.clone()).await.expect("releases init");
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

    let (fixture_addr, _rec) = model_fixture::spawn("127.0.0.1:0".parse().expect("addr"))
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

    sqlx::query("INSERT INTO apps (id, display_name, enabled) VALUES ($1, $1, true), ($2, $2, true)")
        .bind(&app_a)
        .bind(&app_b)
        .execute(&db)
        .await
        .expect("apps");
    sqlx::query("INSERT INTO user_app_access (principal_id, app_id) VALUES ($1, $2)")
        .bind(user_id)
        .bind(&app_a)
        .execute(&db)
        .await
        .expect("user_app_access");

    let model_id = format!("gpt-fixture-{tag}");
    let hidden_model_id = format!("hidden-fixture-{tag}");
    let h = Harness {
        db,
        router,
        mgmt_host,
        app_a,
        app_a_host,
        app_b_host,
        preview_host,
        user_id,
        op_cookie: format!("mw_session={op_tok}"),
        model_id: model_id.clone(),
        hidden_model_id: hidden_model_id.clone(),
    };

    let model_cfg = json!({
        "provider": "http_fixture",
        "endpoint": format!("http://{fixture_addr}"),
        "generate": { "model": "fixture-gen" },
        "embed": { "model": "fixture-embed", "version": "1", "dimensions": 8 },
        "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 }
    });
    for id in [&model_id, &hidden_model_id] {
        let (s, v) = h
            .admin(
                Method::POST,
                "/api/v1/admin/resources",
                json!({ "id": id, "kind": "model", "display_name": id, "config": model_cfg }),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "create resource {id}: {v}");
    }

    sqlx::query("INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES ($1,$2,'model.generate'),($1,$2,'model.embed'),($1,$3,'model.generate')")
        .bind(&h.app_a).bind(&model_id).bind(&hidden_model_id).execute(&h.db).await.expect("app grants");
    sqlx::query("INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1,$2,'model.generate'),($1,$2,'model.embed')")
        .bind(user_id).bind(&model_id).execute(&h.db).await.expect("user grants");

    let (bs, bv) = h
        .admin(
            Method::PUT,
            &format!("/api/v1/admin/budgets/{}", h.app_a),
            json!({ "token_limit": 100_000, "cost_limit_micros": 1_000_000, "max_concurrent": 4 }),
        )
        .await;
    assert_eq!(bs, StatusCode::OK, "budget: {bv}");
    h
}

impl Harness {
    async fn send(&self, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let resp = self.router.clone().oneshot(req).await.expect("infallible");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 1 << 22).await.expect("body");
        (status, headers, bytes.to_vec())
    }

    fn build_req(
        &self,
        method: Method,
        host: &str,
        path: &str,
        extra: &[(&str, &str)],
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
        for (k, v) in extra {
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

    async fn admin(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let origin = format!("http://{}", self.mgmt_host);
        let headers = [
            ("cookie", self.op_cookie.as_str()),
            ("x-csrf-token", CSRF),
            ("origin", origin.as_str()),
        ];
        let (s, _, bytes) = self
            .send(self.build_req(
                method,
                &self.mgmt_host,
                path,
                &headers,
                (!body.is_null()).then_some(body),
            ))
            .await;
        (s, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn create_key(&self, name: &str, extra: Value) -> (String, String) {
        let mut payload = json!({ "name": name, "app_id": self.app_a, "principal_id": self.user_id });
        if let (Some(dst), Some(src)) = (payload.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        let (s, v) = self.admin(Method::POST, "/api/v1/admin/api-keys", payload).await;
        assert_eq!(s, StatusCode::CREATED, "create key {name}: {v}");
        let id = v["id"].as_str().expect("key id").to_owned();
        let token = v["token"].as_str().expect("plaintext token").to_owned();
        assert!(token.starts_with("kkp_") && token.contains('.'), "token: {token}");
        (id, token)
    }

    async fn v1(
        &self,
        method: Method,
        host: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let auth = bearer.map(|t| format!("Bearer {t}"));
        let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("authorization", a.as_str())).collect();
        self.send(self.build_req(method, host, path, &headers, body))
            .await
    }
}

fn parse_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes)
        .unwrap_or_else(|_| panic!("expected JSON, got {}", String::from_utf8_lossy(bytes)))
}

fn assert_err(actual: (StatusCode, HeaderMap, Vec<u8>), status: StatusCode, code: &str) -> Value {
    assert_eq!(
        actual.0,
        status,
        "status mismatch: {}",
        String::from_utf8_lossy(&actual.2)
    );
    let body = parse_json(&actual.2);
    assert_eq!(body["error"]["code"], code, "body: {body}");
    body
}

#[tokio::test]
async fn api_keys_and_openai_gateway_end_to_end() {
    let h = setup().await;

    // 1. Admin creates key and lists it without secret_hash or token.
    let (key_id, token) = h.create_key("ci-gateway", json!({})).await;
    let (ls, lv) = h.admin(Method::GET, "/api/v1/admin/api-keys", Value::Null).await;
    assert_eq!(ls, StatusCode::OK);
    let entry = lv["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|k| k["id"].as_str() == Some(&key_id))
        .expect("listed");
    assert!(entry.get("secret_hash").is_none() && entry.get("token").is_none());

    // 2. GET /v1/models lists only authorized models across management and app_a origins.
    for host in [&h.app_a_host, &h.mgmt_host] {
        let (s, _, b) = h.v1(Method::GET, host, "/v1/models", Some(&token), None).await;
        assert_eq!(s, StatusCode::OK, "models on {host}");
        let mv = parse_json(&b);
        let ids: Vec<_> = mv["data"]
            .as_array()
            .expect("data")
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert_eq!(ids, [h.model_id.as_str()]);
        assert_ne!(h.model_id, h.hidden_model_id);
    }

    // 3. Non-streaming chat completions settles paid_operations with resource_requests.api_key_id.
    let chat_body = json!({ "model": h.model_id, "messages": [{ "role": "user", "content": "Say hello gateway" }], "max_tokens": 32 });
    let (cs, _, cb) = h
        .v1(
            Method::POST,
            &h.app_a_host,
            "/v1/chat/completions",
            Some(&token),
            Some(chat_body.clone()),
        )
        .await;
    assert_eq!(cs, StatusCode::OK, "chat: {}", String::from_utf8_lossy(&cb));
    let cv = parse_json(&cb);
    assert_eq!(cv["object"], "chat.completion");
    assert!(
        cv["choices"][0]["message"]["content"]
            .as_str()
            .expect("content")
            .contains("Fixture answer:")
    );
    assert!(cv["usage"]["total_tokens"].as_i64().expect("usage") > 0);

    let key_uuid: Uuid = key_id.parse().expect("uuid");
    let attr_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM resource_requests q JOIN paid_operations o ON o.request_id = q.id WHERE q.api_key_id = $1 AND o.state = 'settled'",
    )
    .bind(key_uuid).fetch_one(&h.db).await.expect("attribution");
    assert_eq!(attr_count, 1);

    // 4. Streaming SSE chat completions returns chunks, finish_reason, usage, and [DONE].
    let mut stream_body = chat_body;
    stream_body["stream"] = json!(true);
    stream_body["stream_options"] = json!({ "include_usage": true });
    let (ss, sh, sb) = h
        .v1(
            Method::POST,
            &h.app_a_host,
            "/v1/chat/completions",
            Some(&token),
            Some(stream_body),
        )
        .await;
    assert_eq!(ss, StatusCode::OK);
    assert!(
        sh.get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("text/event-stream")
    );
    let sse = String::from_utf8(sb).expect("utf8 sse");
    let payloads: Vec<&str> = sse.lines().filter_map(|l| l.strip_prefix("data: ")).collect();
    assert_eq!(payloads.last().copied(), Some("[DONE]"));
    let (mut streamed, mut saw_stop, mut saw_usage) = (String::new(), false, false);
    for raw in &payloads[..payloads.len() - 1] {
        let chunk: Value = serde_json::from_str(raw).expect("chunk json");
        assert_eq!(chunk["object"], "chat.completion.chunk");
        if let Some(first) = chunk["choices"].as_array().and_then(|c| c.first()) {
            if let Some(txt) = first["delta"]["content"].as_str() {
                streamed.push_str(txt);
            }
            saw_stop |= first["finish_reason"].as_str() == Some("stop");
        } else if chunk["usage"]["total_tokens"].as_i64().is_some_and(|t| t > 0) {
            saw_usage = true;
        }
    }
    assert!(streamed.contains("Fixture answer:") && saw_stop && saw_usage);

    // 5. Embeddings support single and array inputs.
    for input in [json!("one"), json!(["alpha", "beta"])] {
        let n = input.as_array().map_or(1, |a| a.len());
        let (es, _, eb) = h
            .v1(
                Method::POST,
                &h.app_a_host,
                "/v1/embeddings",
                Some(&token),
                Some(json!({ "model": h.model_id, "input": input })),
            )
            .await;
        assert_eq!(es, StatusCode::OK, "embed: {}", String::from_utf8_lossy(&eb));
        let ev = parse_json(&eb);
        assert_eq!(ev["data"].as_array().expect("data").len(), n);
        assert!(ev["usage"]["prompt_tokens"].as_i64().is_some_and(|t| t > 0));
    }

    // 6a. Missing, malformed, wrong-secret Bearer -> 401; cookie-only /v1/* -> 401.
    for bearer in [
        None,
        Some("kkp_badprefix.secret"),
        Some(&format!("{}.wrongsecret1234567", &token[..12])),
    ] {
        assert_err(
            h.v1(Method::GET, &h.app_a_host, "/v1/models", bearer, None).await,
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
        );
    }
    assert_err(
        h.send(h.build_req(
            Method::GET,
            &h.mgmt_host,
            "/v1/models",
            &[("cookie", &h.op_cookie)],
            None,
        ))
        .await,
        StatusCode::UNAUTHORIZED,
        "invalid_api_key",
    );

    // 6b. Wrong app origin -> 403 origin_mismatch; preview origin -> 404 not_found.
    assert_err(
        h.v1(Method::GET, &h.app_b_host, "/v1/models", Some(&token), None)
            .await,
        StatusCode::FORBIDDEN,
        "origin_mismatch",
    );
    assert_err(
        h.v1(Method::GET, &h.preview_host, "/v1/models", Some(&token), None)
            .await,
        StatusCode::NOT_FOUND,
        "not_found",
    );

    // 6c. Scope enforcement: embed-only key fails chat (403) and succeeds embeddings (200).
    let (_, embed_tok) = h
        .create_key("embed-only", json!({ "scopes": ["model.embed"] }))
        .await;
    assert_err(
        h.v1(
            Method::POST,
            &h.app_a_host,
            "/v1/chat/completions",
            Some(&embed_tok),
            Some(json!({ "model": h.model_id, "messages": [{ "role": "user", "content": "hi" }] })),
        )
        .await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    assert_eq!(
        h.v1(
            Method::POST,
            &h.app_a_host,
            "/v1/embeddings",
            Some(&embed_tok),
            Some(json!({ "model": h.model_id, "input": "ok" }))
        )
        .await
        .0,
        StatusCode::OK
    );

    // 6d. Per-key RPM cap rejects the 3rd rapid call with 429 + Retry-After.
    let (_, rpm_tok) = h.create_key("rpm-two", json!({ "rpm_limit": 2 })).await;
    for _ in 0..2 {
        assert_eq!(
            h.v1(Method::GET, &h.app_a_host, "/v1/models", Some(&rpm_tok), None)
                .await
                .0,
            StatusCode::OK
        );
    }
    let r429 = h
        .v1(Method::GET, &h.app_a_host, "/v1/models", Some(&rpm_tok), None)
        .await;
    assert!(r429.1.get(header::RETRY_AFTER).is_some());
    assert_err(r429, StatusCode::TOO_MANY_REQUESTS, "rate_limit_exceeded");

    // 6e. Per-key monthly budget cap enforces insufficient_quota even while app_budgets has room.
    let (_, bud_tok) = h
        .create_key("low-budget", json!({ "monthly_budget_micros": 1 }))
        .await;
    let bv2 = assert_err(h.v1(Method::POST, &h.app_a_host, "/v1/chat/completions", Some(&bud_tok), Some(json!({ "model": h.model_id, "messages": [{ "role": "user", "content": "budget check" }], "max_tokens": 16 }))).await, StatusCode::TOO_MANY_REQUESTS, "allowance_exhausted");
    assert_eq!(bv2["error"]["type"], "insufficient_quota");

    // 6f. Expired key returns 401 api_key_expired.
    let (exp_id, exp_tok) = h.create_key("expired-key", json!({ "expires_in_days": 1 })).await;
    sqlx::query("UPDATE api_keys SET expires_at = now() - interval '1 hour' WHERE id = $1")
        .bind(exp_id.parse::<Uuid>().expect("exp uuid"))
        .execute(&h.db)
        .await
        .expect("expire");
    assert_err(
        h.v1(Method::GET, &h.app_a_host, "/v1/models", Some(&exp_tok), None)
            .await,
        StatusCode::UNAUTHORIZED,
        "api_key_expired",
    );

    // 6g. Revocation invalidates the key immediately.
    let (rvs, rvv) = h
        .admin(
            Method::POST,
            &format!("/api/v1/admin/api-keys/{key_id}/revoke"),
            json!({}),
        )
        .await;
    assert_eq!(rvs, StatusCode::OK, "revoke: {rvv}");
    assert!(rvv["revoked_at"].as_str().is_some());
    assert_err(
        h.v1(Method::GET, &h.app_a_host, "/v1/models", Some(&token), None)
            .await,
        StatusCode::UNAUTHORIZED,
        "api_key_revoked",
    );
}
