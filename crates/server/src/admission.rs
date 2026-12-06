//! Global in-flight cap (`kernel::config::MAX_CONCURRENT_REQUESTS`). Past it, new requests are refused with
//! `503 overloaded` instead of queueing without bound. One extra permit is reserved for
//! credential-free `GET /healthz` liveness probes so saturated instances stay alive while `/readyz`
//! sheds traffic. Permits cover producing the response head; streamed bodies are bounded by their
//! own owners and by the connection's write stall limit (`write_stall`).

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, Code,
    api_key::{classify_path, gateway_error_response, mcp_modern_headers},
};
use tokio::sync::Semaphore;

/// Shared concurrency permits for ordinary requests plus one reserved liveness probe slot.
#[derive(Clone)]
pub struct Slots {
    ordinary: Arc<Semaphore>,
    liveness: Arc<Semaphore>,
}

impl Slots {
    pub fn new(ordinary: usize) -> Self {
        Self {
            ordinary: Arc::new(Semaphore::new(ordinary)),
            liveness: Arc::new(Semaphore::new(1)),
        }
    }

    #[cfg(test)]
    pub(crate) fn try_acquire_ordinary_owned(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.ordinary).try_acquire_owned().ok()
    }
}

fn is_liveness_probe(req: &Request) -> bool {
    req.method() == Method::GET
        && req.uri().path() == "/healthz"
        && req.uri().query().is_none()
        && !req.headers().contains_key(header::COOKIE)
        && !req.headers().contains_key(header::AUTHORIZATION)
        && !req.headers().contains_key("x-api-key")
}

pub async fn limit(State(slots): State<Slots>, req: Request, next: Next) -> Response {
    let permit = match slots.ordinary.try_acquire() {
        Ok(permit) => Ok(permit),
        Err(_) if is_liveness_probe(&req) => slots.liveness.try_acquire(),
        Err(err) => Err(err),
    };
    match permit {
        Ok(_permit) => next.run(req).await,
        Err(_) => match classify_path(req.uri().path()) {
            Some(surface) => gateway_error_response(
                surface,
                mcp_modern_headers(req.headers()),
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "overloaded",
                "The gateway is busy. Retry shortly.",
            ),
            None => ApiError::new(Code::Overloaded).into_response(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::{
        Router,
        body::{Body, to_bytes},
        extract::State,
        middleware,
        routing::get,
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;

    async fn send(router: &Router, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let resp = router.clone().oneshot(req).await.expect("oneshot");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.expect("body");
        (status, headers, bytes.to_vec())
    }

    fn json_body(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).expect("json body")
    }

    #[tokio::test]
    async fn liveness_probe_uses_reserved_slot_under_saturation_and_bounds_concurrency() {
        #[derive(Clone, Default)]
        struct Gate {
            work_entered: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
            work_release: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
            probe_entered: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
            probe_release: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
        }

        let (work_in_tx, work_in_rx) = tokio::sync::oneshot::channel();
        let (work_go_tx, work_go_rx) = tokio::sync::oneshot::channel();
        let (probe_in_tx, probe_in_rx) = tokio::sync::oneshot::channel();
        let (probe_go_tx, probe_go_rx) = tokio::sync::oneshot::channel();

        let gate = Gate {
            work_entered: Arc::new(Mutex::new(Some(work_in_tx))),
            work_release: Arc::new(Mutex::new(Some(work_go_rx))),
            probe_entered: Arc::new(Mutex::new(Some(probe_in_tx))),
            probe_release: Arc::new(Mutex::new(Some(probe_go_rx))),
        };

        let router = Router::new()
            .route(
                "/work",
                get(|State(g): State<Gate>| async move {
                    let tx = g.work_entered.lock().expect("lock").take();
                    let rx = g.work_release.lock().expect("lock").take();
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    "work"
                }),
            )
            .route(
                "/healthz",
                get(|State(g): State<Gate>| async move {
                    let tx = g.probe_entered.lock().expect("lock").take();
                    let rx = g.probe_release.lock().expect("lock").take();
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    "ok"
                }),
            )
            .with_state(gate)
            .layer(middleware::from_fn_with_state(Slots::new(1), limit));

        // 1. Occupy the sole ordinary permit cleanly via /work.
        let r_work = router.clone();
        let mut work_task = tokio::spawn(async move {
            send(
                &r_work,
                Request::builder().uri("/work").body(Body::empty()).expect("req"),
            )
            .await
        });
        tokio::select! {
            res = work_in_rx => res.expect("work entered"),
            early = &mut work_task => panic!("work finished before entering handler: {early:?}"),
        }

        // 2. First credential-free GET /healthz claims the reserved permit and pauses at the barrier.
        let r_probe = router.clone();
        let mut probe_task = tokio::spawn(async move {
            send(
                &r_probe,
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
        });
        tokio::select! {
            res = probe_in_rx => res.expect("probe 1 entered"),
            early = &mut probe_task => panic!("probe 1 finished before entering handler: {early:?}"),
        }

        // 3. A second concurrent GET /healthz fails immediately with 503 overloaded.
        let (s2, _, b2) = send(
            &router,
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(s2, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json_body(&b2)["error"]["code"], "overloaded");

        // 4. Release probe #1 -> 200 ok.
        probe_go_tx.send(()).expect("release probe 1");
        let (s1, _, b1) = probe_task.await.expect("join probe 1");
        assert_eq!(s1, StatusCode::OK);
        assert_eq!(b1, b"ok");

        // 5. While /work still saturates ordinary permits, probe #3 reuses the reserved permit.
        let (s3, _, b3) = send(
            &router,
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(s3, StatusCode::OK);
        assert_eq!(b3, b"ok");

        // 6. Release /work -> 200 work.
        work_go_tx.send(()).expect("release work");
        let (sw, _, bw) = work_task.await.expect("join work");
        assert_eq!(sw, StatusCode::OK);
        assert_eq!(bw, b"work");
    }

    #[tokio::test]
    async fn non_eligible_requests_do_not_consume_reserved_liveness_permit() {
        let slots = Slots::new(1);
        let _saturated = slots
            .try_acquire_ordinary_owned()
            .expect("hold sole ordinary permit");

        let router = Router::new()
            .route("/healthz", get(|| async { "ok" }).post(|| async { "post" }))
            .route("/healthz/", get(|| async { "slash" }))
            .route("/readyz", get(|| async { "ready" }))
            .route("/_mw/api/v1/app", get(|| async { "app" }))
            .layer(middleware::from_fn_with_state(slots, limit));

        for (label, method, uri, extra_hdrs) in [
            ("GET /readyz", Method::GET, "/readyz", vec![]),
            ("GET /_mw/api/v1/app", Method::GET, "/_mw/api/v1/app", vec![]),
            ("POST /healthz", Method::POST, "/healthz", vec![]),
            ("HEAD /healthz", Method::HEAD, "/healthz", vec![]),
            ("GET /healthz/", Method::GET, "/healthz/", vec![]),
            ("GET /healthz?a=1", Method::GET, "/healthz?a=1", vec![]),
            ("GET /healthz?", Method::GET, "/healthz?", vec![]),
            (
                "GET /healthz with Cookie",
                Method::GET,
                "/healthz",
                vec![(header::COOKIE, "__Host-mw_session=abc")],
            ),
            (
                "GET /healthz with empty Cookie",
                Method::GET,
                "/healthz",
                vec![(header::COOKIE, "")],
            ),
            (
                "GET /healthz with Authorization",
                Method::GET,
                "/healthz",
                vec![(header::AUTHORIZATION, "Bearer kkp_12345678.secret")],
            ),
            (
                "GET /healthz with x-api-key",
                Method::GET,
                "/healthz",
                vec![(
                    header::HeaderName::from_static("x-api-key"),
                    "kkp_12345678.secret",
                )],
            ),
        ] {
            let is_head = method == Method::HEAD;
            let mut b = Request::builder().method(method).uri(uri);
            for (k, v) in extra_hdrs {
                b = b.header(k, v);
            }
            let (s, _, body) = send(&router, b.body(Body::empty()).expect("req")).await;
            assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{label}");
            if !is_head || !body.is_empty() {
                assert_eq!(json_body(&body)["error"]["code"], "overloaded", "{label}");
            }
        }

        // Gateway surfaces preserve protocol-native 503 shapes when saturated.
        let (so, _, bo) = send(
            &router,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(so, StatusCode::SERVICE_UNAVAILABLE);
        let vo = json_body(&bo);
        assert_eq!(vo["error"]["type"], "service_unavailable");
        assert_eq!(vo["error"]["code"], "overloaded");

        let (sm, _, bm) = send(
            &router,
            Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(sm, StatusCode::SERVICE_UNAVAILABLE);
        let vm = json_body(&bm);
        assert_eq!(vm["jsonrpc"], "2.0");
        assert_eq!(vm["error"]["code"], -32603);
        assert_eq!(vm["error"]["data"]["code"], "overloaded");

        // Credential-free GET /healthz still succeeds because none of the above touched the slot.
        let (sh, _, bh) = send(
            &router,
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(sh, StatusCode::OK);
        assert_eq!(bh, b"ok");
    }

    #[tokio::test]
    async fn router_wiring_preserves_origin_request_id_and_management_headers_under_saturation() {
        let dir = std::env::temp_dir().join(format!("kg-admission-test-{}", std::process::id()));
        let cfg: kernel::Config = serde_json::from_value(json!({
            "listen": "127.0.0.1:0",
            "database_url": "env:MW_TEST_UNUSED",
            "artifacts_dir": dir.join("artifacts"),
            "staging_dir": dir.join("staging"),
            "console_dir": &dir,
            "connection_secrets_dir": &dir,
            "dev_insecure_cookies": true,
            "oidc": { "issuer": "http://127.0.0.1:9", "client_id": "test" },
            "origins": [
                { "host": "console.localhost", "kind": "management", "public_url": "http://console.localhost" },
                { "host": "app.localhost", "kind": "app", "app": "demo", "public_url": "http://app.localhost" }
            ]
        }))
        .expect("config json");
        cfg.validate().expect("valid config");

        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .expect("lazy pool");
        let kernel = kernel::Kernel {
            config: Arc::new(cfg),
            db,
        };
        let slots = Slots::new(1);
        let _saturated = slots
            .try_acquire_ordinary_owned()
            .expect("hold sole ordinary permit");
        let router =
            crate::wrap_origin_layers(crate::health::router(), kernel, slots).expect("wrap_origin_layers");

        // 1. Unknown host still fails origin resolution (421 unknown_origin) before admission,
        // returning a matching x-mw-request-id header and omitting traceparent.
        let (su, hu, bu) = send(
            &router,
            Request::builder()
                .uri("/healthz")
                .header(header::HOST, "unknown.localhost")
                .header(
                    "traceparent",
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                )
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(su, StatusCode::MISDIRECTED_REQUEST);
        let unknown_body = json_body(&bu);
        assert_eq!(unknown_body["error"]["code"], "unknown_origin");
        let unknown_rid = hu
            .get("x-mw-request-id")
            .and_then(|v| v.to_str().ok())
            .expect("421 x-mw-request-id");
        assert!(sqlx::types::Uuid::parse_str(unknown_rid).is_ok());
        assert_eq!(unknown_body["error"]["request_id"], unknown_rid);
        assert!(hu.get("traceparent").is_none(), "421 must omit traceparent");

        // 2. Credential-free probe on management origin returns 200 ok with request id + headers
        // and touches neither database nor filesystem.
        let (sk, hk, bk) = send(
            &router,
            Request::builder()
                .uri("/healthz")
                .header(header::HOST, "console.localhost")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(sk, StatusCode::OK);
        assert_eq!(bk, b"ok");
        assert!(
            hk.get("x-mw-request-id")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(
            hk.get("x-content-type-options").and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            hk.get("x-frame-options").and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert!(hk.contains_key("content-security-policy"));

        // 3. Probe carrying a session cookie (`mw_session` when `dev_insecure_cookies` is set) is
        // rejected at admission and never reaches session DB lookup.
        let (sc, hc, bc) = send(
            &router,
            Request::builder()
                .uri("/healthz")
                .header(header::HOST, "console.localhost")
                .header(header::COOKIE, "mw_session=abc")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(sc, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json_body(&bc)["error"]["code"], "overloaded");
        assert!(hc.contains_key("x-mw-request-id"));
        assert_eq!(
            hc.get("x-content-type-options").and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );

        // 4. /readyz uses ordinary admission and sheds traffic with 503 when saturated.
        let (sr, hr, br) = send(
            &router,
            Request::builder()
                .uri("/readyz")
                .header(header::HOST, "console.localhost")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(sr, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json_body(&br)["error"]["code"], "overloaded");
        assert!(hr.contains_key("x-mw-request-id"));
        assert_eq!(
            hr.get("x-content-type-options").and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );

        // 5. Gateway route under saturation keeps OpenAI error shape, request id, and app baseline headers.
        let (sg, hg, bg) = send(
            &router,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header(header::HOST, "app.localhost")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(sg, StatusCode::SERVICE_UNAVAILABLE);
        let vg = json_body(&bg);
        assert_eq!(vg["error"]["type"], "service_unavailable");
        assert_eq!(vg["error"]["code"], "overloaded");
        assert!(hg.contains_key("x-mw-request-id"));
        assert_eq!(
            hg.get("x-content-type-options").and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
    }
}
