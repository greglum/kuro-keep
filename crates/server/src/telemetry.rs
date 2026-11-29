//! Structured JSON logging, log filter resolution, runtime env checks, and request access logs.

use std::time::Instant;

use axum::{extract::Request, http::Method, middleware::Next, response::Response};
use kernel::{
    Config,
    config::ConfigError,
    context::{RequestCtx, bounded_method, classify_surface},
    trace_context::TraceContext,
};

/// Resolve the log filter directive (`KUROKEEP_LOG` > `KUROGATE_LOG` > `MW_LOG` > `RUST_LOG` > `"info"`).
pub fn resolve_log_directive() -> String {
    resolve_log_directive_with(|k| std::env::var(k))
}

/// Injectable-lookup variant of [`resolve_log_directive`] for unit tests.
pub fn resolve_log_directive_with(lookup: impl FnMut(&str) -> Result<String, std::env::VarError>) -> String {
    kernel::env::env_var_chain_with(&["KUROKEEP_LOG", "KUROGATE_LOG", "MW_LOG", "RUST_LOG"], lookup)
        .unwrap_or_else(|| "info".to_owned())
}

/// Initialize the global JSON tracing subscriber with `with_current_span(true)`.
pub fn init_tracing() {
    let directive = resolve_log_directive();
    let filter = tracing_subscriber::EnvFilter::try_new(&directive)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .json()
        .with_current_span(true)
        .with_env_filter(filter)
        .try_init();
}

/// Validate config against the active runtime environment (`KUROKEEP_ENV` > `KUROGATE_ENV` > `MW_ENV` > `MIDDLEWARE_ENV`).
pub fn validate_runtime_env(config: &Config) -> Result<(), ConfigError> {
    config.validate_runtime_env(kernel::env::runtime_env().as_deref())
}

/// Emit one structured access log line per recognized-origin request inside `resolve_origin`.
/// `GET /healthz` logs at `DEBUG`; all other routes log at `INFO`. Headers, query strings,
/// cookies, tokens, bodies, and raw `tracestate` are never logged.
pub async fn access_log(req: Request, next: Next) -> Response {
    let started = Instant::now();
    let is_healthz = req.method() == Method::GET && req.uri().path() == "/healthz";
    let method = bounded_method(req.method());
    let ctx = req.extensions().get::<RequestCtx>().cloned();
    let origin_kind = ctx.as_ref().map(|c| c.origin.kind);
    let app_id = ctx.as_ref().and_then(|c| c.app_id().map(str::to_owned));
    let surface = origin_kind.map(|k| classify_surface(req.uri().path(), k));

    let response = next.run(req).await;
    let status = response.status().as_u16();
    let latency_ms = started.elapsed().as_millis() as u64;
    let request_id = ctx.as_ref().map(|c| c.id.to_string());
    let trace = ctx.as_ref().map(|c| &c.trace);
    let trace_id = trace.map(TraceContext::trace_id_hex);
    let span_id = trace.map(TraceContext::span_id_hex);

    if is_healthz {
        tracing::debug!(
            request_id = request_id.as_deref(),
            trace_id = trace_id.as_deref(),
            span_id = span_id.as_deref(),
            ?origin_kind,
            app_id = app_id.as_deref(),
            method,
            surface,
            status,
            latency_ms,
            "request completed"
        );
    } else {
        tracing::info!(
            request_id = request_id.as_deref(),
            trace_id = trace_id.as_deref(),
            span_id = span_id.as_deref(),
            ?origin_kind,
            app_id = app_id.as_deref(),
            method,
            surface,
            status,
            latency_ms,
            "request completed"
        );
    }

    response
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        env::VarError,
        sync::{Arc, Mutex},
    };

    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{HeaderMap, StatusCode, header},
        routing::get,
    };
    use kernel::{ApiError, Kernel};
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use tracing::instrument::WithSubscriber as _;

    use super::*;

    const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const PARENT_ID: &str = "00f067aa0ba902b7";

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl LogBuffer {
        fn lines(&self) -> Vec<Value> {
            let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&guard)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).expect("valid json log line"))
                .collect()
        }

        fn raw_text(&self) -> String {
            let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&guard).into_owned()
        }
    }

    impl std::io::Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
        type Writer = LogBuffer;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn capture_dispatch(level: &str) -> (tracing::Dispatch, LogBuffer) {
        let buf = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_current_span(true)
            .with_env_filter(tracing_subscriber::EnvFilter::new(level))
            .with_writer(buf.clone())
            .finish();
        (tracing::Dispatch::new(subscriber), buf)
    }

    fn test_router(slots: crate::admission::Slots) -> Router {
        let dir = std::env::temp_dir().join(format!("kg-telemetry-test-{}", std::process::id()));
        let cfg: Config = serde_json::from_value(json!({
            "listen": "127.0.0.1:0",
            "database_url": "env:MW_TEST_UNUSED",
            "artifacts_dir": dir.join("artifacts"),
            "staging_dir": dir.join("staging"),
            "console_dir": &dir,
            "connection_secrets_dir": &dir,
            "dev_insecure_cookies": true,
            "oidc": { "issuer": "http://127.0.0.1:9", "client_id": "test" },
            "origins": [{ "host": "console.localhost", "kind": "management", "public_url": "http://console.localhost" }]
        }))
        .expect("config json");
        cfg.validate().expect("valid config");
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .expect("lazy pool");
        let routes = Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .route(
                "/ok",
                get(
                    |axum::Extension(ctx): axum::Extension<super::RequestCtx>| async move {
                        let trace = &ctx.trace;
                        axum::Json(json!({
                            "trace_id": trace.trace_id_hex(),
                            "span_id": trace.span_id_hex(),
                            "parent_span_id": trace.parent_span_id_hex(),
                            "sampled": trace.sampled,
                            "tracestate": trace.tracestate,
                        }))
                    },
                ),
            )
            .route("/boom", get(|| async { ApiError::internal("synthetic failure") }));
        crate::wrap_origin_layers(
            routes,
            Kernel {
                config: Arc::new(cfg),
                db,
            },
            slots,
        )
        .expect("wrap_origin_layers")
    }

    async fn send(
        router: &Router,
        uri: &str,
        host: &str,
        extra: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut b = Request::builder().uri(uri).header(header::HOST, host);
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let resp = router
            .clone()
            .oneshot(b.body(Body::empty()).expect("req"))
            .await
            .expect("oneshot");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.expect("body");
        (status, headers, bytes.to_vec())
    }

    fn hdr_str<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
        h.get(name).and_then(|v| v.to_str().ok()).expect(name)
    }

    #[test]
    fn log_directive_precedence_prefers_kurokeep_then_kurogate_then_mw_then_rust() {
        let lookup = |entries: &[(&str, &str)]| {
            let table: HashMap<String, String> = entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            move |k: &str| table.get(k).cloned().ok_or(VarError::NotPresent)
        };
        assert_eq!(
            resolve_log_directive_with(lookup(&[
                ("KUROKEEP_LOG", "trace"),
                ("KUROGATE_LOG", "debug"),
                ("MW_LOG", "warn"),
                ("RUST_LOG", "error")
            ])),
            "trace"
        );
        assert_eq!(
            resolve_log_directive_with(lookup(&[
                ("KUROKEEP_LOG", " "),
                ("KUROGATE_LOG", "debug"),
                ("MW_LOG", "warn"),
                ("RUST_LOG", "error")
            ])),
            "debug"
        );
        assert_eq!(
            resolve_log_directive_with(lookup(&[
                ("KUROGATE_LOG", " "),
                ("MW_LOG", "warn"),
                ("RUST_LOG", "error")
            ])),
            "warn"
        );
        assert_eq!(
            resolve_log_directive_with(lookup(&[("RUST_LOG", "trace")])),
            "trace"
        );
        assert_eq!(resolve_log_directive_with(lookup(&[])), "info");
    }

    #[tokio::test]
    async fn traceparent_propagation_and_tracestate_suppression_across_router() {
        let router = test_router(crate::admission::Slots::new(4));
        let inbound_tp = format!("00-{TRACE_ID}-{PARENT_ID}-03");

        // Valid inbound traceparent + tracestate: keep trace_id, mask flags, never echo tracestate.
        let (s, h, body) = send(
            &router,
            "/ok",
            "console.localhost",
            &[
                ("traceparent", &inbound_tp),
                ("tracestate", "congo=secret-vendor-token,rojo=1"),
            ],
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert!(!h.contains_key("tracestate"));
        assert!(h.contains_key("x-mw-request-id"));
        let payload: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["trace_id"], TRACE_ID);
        assert_eq!(payload["parent_span_id"], PARENT_ID);
        assert_eq!(payload["sampled"], true);
        assert_eq!(payload["tracestate"], "congo=secret-vendor-token,rojo=1");
        assert_eq!(
            hdr_str(&h, "traceparent"),
            format!(
                "00-{TRACE_ID}-{}-01",
                payload["span_id"].as_str().expect("span_id")
            )
        );

        // Absent, malformed, or duplicate traceparent generates fresh unsampled traceparent.
        for bad in [
            vec![("tracestate", "congo=dropped")],
            vec![
                ("traceparent", "00-nothex-00f067aa0ba902b7-01"),
                ("tracestate", "congo=dropped"),
            ],
            vec![
                ("traceparent", &inbound_tp),
                ("traceparent", &inbound_tp),
                ("tracestate", "congo=dropped"),
            ],
        ] {
            let (s, h, bytes) = send(&router, "/ok", "console.localhost", &bad).await;
            assert_eq!(s, StatusCode::OK);
            assert!(!h.contains_key("tracestate"));
            let v: Value = serde_json::from_slice(&bytes).expect("json");
            assert_ne!(v["trace_id"], TRACE_ID);
            assert_eq!(v["parent_span_id"], Value::Null);
            assert_eq!(v["sampled"], false);
            assert_eq!(v["tracestate"], Value::Null);
            assert!(hdr_str(&h, "traceparent").ends_with("-00"));
        }

        // Invalid tracestate is dropped silently without failing HTTP or traceparent.
        let (s3, h3, b3) = send(
            &router,
            "/ok",
            "console.localhost",
            &[("traceparent", &inbound_tp), ("tracestate", "INVALID_KEY=1")],
        )
        .await;
        assert_eq!(s3, StatusCode::OK);
        assert!(!h3.contains_key("tracestate"));
        let v3: Value = serde_json::from_slice(&b3).expect("json");
        assert_eq!(v3["trace_id"], TRACE_ID);
        assert_eq!(v3["tracestate"], Value::Null);
    }

    #[tokio::test]
    async fn json_logs_correlate_errors_and_completion_while_skipping_unknown_origin_and_info_healthz() {
        let router = test_router(crate::admission::Slots::new(4));
        let (dispatch, buf) = capture_dispatch("info");

        async {
            let (su, _, _) = send(&router, "/ok", "rogue.localhost", &[]).await;
            assert_eq!(su, StatusCode::MISDIRECTED_REQUEST);

            let (sh, hh, _) = send(&router, "/healthz", "console.localhost", &[]).await;
            assert_eq!(sh, StatusCode::OK);
            assert!(hh.contains_key("traceparent"));

            let inbound_tp = format!("00-{TRACE_ID}-{PARENT_ID}-01");
            let (sb, hb, bb) = send(
                &router,
                "/boom",
                "console.localhost",
                &[
                    ("traceparent", &inbound_tp),
                    ("tracestate", "vendor=secret-do-not-log"),
                ],
            )
            .await;
            assert_eq!(sb, StatusCode::INTERNAL_SERVER_ERROR);
            let req_id = hdr_str(&hb, "x-mw-request-id");
            let span_id = hdr_str(&hb, "traceparent").split('-').nth(2).expect("span id");
            let err_json: Value = serde_json::from_slice(&bb).expect("error body");
            assert_eq!(err_json["error"]["code"], "internal");
            assert_eq!(err_json["error"]["request_id"], req_id);

            let raw_logs = buf.raw_text();
            assert!(!raw_logs.contains("secret-do-not-log"));
            assert!(!raw_logs.contains("rogue.localhost"));

            let lines = buf.lines();
            assert_eq!(lines.len(), 2, "{lines:?}");
            let err_line = lines
                .iter()
                .find(|l| l["fields"]["message"] == "internal error")
                .expect("err log");
            assert_eq!(err_line["fields"]["request_id"], req_id);
            assert_eq!(err_line["fields"]["trace_id"], TRACE_ID);
            assert_eq!(err_line["fields"]["span_id"], span_id);
            assert_eq!(err_line["span"]["name"], "http_request");
            assert_eq!(err_line["span"]["trace_id"], TRACE_ID);
            assert_eq!(err_line["span"]["span_id"], span_id);
            assert_eq!(err_line["span"]["request_id"], req_id);

            let access_line = lines
                .iter()
                .find(|l| l["fields"]["message"] == "request completed")
                .expect("access log");
            assert_eq!(access_line["fields"]["status"], 500);
            assert_eq!(access_line["fields"]["request_id"], req_id);
            assert_eq!(access_line["fields"]["trace_id"], TRACE_ID);
            assert_eq!(access_line["fields"]["span_id"], span_id);
        }
        .with_subscriber(dispatch)
        .await;
    }

    #[tokio::test]
    async fn saturated_admission_still_carries_traceparent_request_id_and_access_log() {
        let slots = crate::admission::Slots::new(1);
        let _held = slots
            .try_acquire_ordinary_owned()
            .expect("saturate ordinary slot");
        let router = test_router(slots);
        let (dispatch, buf) = capture_dispatch("debug");

        async {
            let inbound_tp = format!("00-{TRACE_ID}-{PARENT_ID}-01");
            let (status, headers, body) = send(
                &router,
                "/ok",
                "console.localhost",
                &[("traceparent", &inbound_tp), ("tracestate", "congo=hidden-state")],
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(!headers.contains_key("tracestate"));
            let req_id = hdr_str(&headers, "x-mw-request-id");
            assert!(hdr_str(&headers, "traceparent").starts_with(&format!("00-{TRACE_ID}-")));
            let body_json: Value = serde_json::from_slice(&body).expect("json");
            assert_eq!(body_json["error"]["code"], "overloaded");
            assert_eq!(body_json["error"]["request_id"], req_id);

            let lines = buf.lines();
            let line = lines
                .iter()
                .find(|l| l["fields"]["message"] == "request completed")
                .expect("503 access log");
            assert_eq!(line["fields"]["status"], 503);
            assert_eq!(line["fields"]["trace_id"], TRACE_ID);
            assert_eq!(line["fields"]["request_id"], req_id);
        }
        .with_subscriber(dispatch)
        .await;
    }
}
