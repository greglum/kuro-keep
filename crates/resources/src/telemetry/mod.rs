//! Per-instance OpenTelemetry GenAI OTLP/HTTP JSON trace and metric exporter plus W3C
//! `traceparent` helpers. Zero process-global mutable state; non-blocking `try_send` enqueue.

pub mod histograms;
pub mod http_span;
pub mod otlp;
pub mod record;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::http::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use kernel::{
    config::TelemetryConfig,
    trace_context::{OutboundTrace, TraceContext},
};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

pub use self::record::ModelObservation;
use self::{
    histograms::GenAiHistograms,
    otlp::{SpanRecord, encode_metrics, encode_traces},
};

const MAX_QUEUE_BYTES: usize = 16 * 1024 * 1024;
const MAX_COLLECTOR_RESP_BYTES: usize = 64 * 1024;

/// Optional OTLP/HTTP JSON exporter handle stored inside [`crate::state::Shared`].
pub struct Telemetry {
    inner: Option<Arc<Enabled>>,
}

type ShutdownSignal = (Instant, oneshot::Sender<()>);

pub(super) struct Enabled {
    pub tx: mpsc::Sender<SpanRecord>,
    pub histograms: Arc<GenAiHistograms>,
    pub dropped: Arc<AtomicU64>,
    queued_bytes: Arc<AtomicUsize>,
    shutdown_tx: Mutex<Option<oneshot::Sender<ShutdownSignal>>>,
}

struct Exporter {
    http: reqwest::Client,
    traces_url: String,
    metrics_url: String,
    headers: HeaderMap,
    resource_attrs: Vec<(String, String)>,
    interval: Duration,
    max_batch_size: usize,
}

impl Telemetry {
    /// No-op telemetry handle used when `[telemetry].endpoint` is unset or in unit tests.
    pub fn disabled() -> Arc<Self> {
        Arc::new(Self { inner: None })
    }

    /// Current wall-clock timestamp in UNIX nanoseconds for OTLP spans and metrics.
    pub fn now_unix_nano() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    }

    /// Validate `[telemetry]` egress policy, resolve `SecretRef` headers, and spawn the
    /// background OTLP/HTTP JSON exporter task.
    pub async fn init(cfg: &TelemetryConfig, dev_insecure_cookies: bool) -> Result<Arc<Self>, String> {
        let Some(ep) = cfg.endpoint.as_deref() else {
            return Ok(Self::disabled());
        };
        let allow_private = cfg.allow_private_endpoint || dev_insecure_cookies;
        let parsed = crate::egress::check_url(ep, allow_private, !cfg.headers.is_empty())
            .map_err(|e| format!("telemetry endpoint refused by egress policy: {e}"))?;
        let base = parsed.as_str().trim_end_matches('/');
        let traces_url = format!("{base}/v1/traces");
        let metrics_url = format!("{base}/v1/metrics");

        let http = crate::model::http_client(
            Duration::from_secs(cfg.export_timeout_secs),
            crate::egress::Reach {
                allow_private,
                private_only: false,
            },
        )?;

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        for (name, secret_ref) in &cfg.headers {
            let secret = secret_ref
                .resolve_blocking_pool()
                .await
                .map_err(|_| format!("cannot resolve telemetry header '{name}'"))?;
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("invalid telemetry header name '{name}'"))?;
            let mut val = HeaderValue::from_str(secret.expose())
                .map_err(|_| format!("telemetry header '{name}' contains invalid characters"))?;
            val.set_sensitive(true);
            headers.insert(header_name, val);
        }

        let mut resource_attrs = vec![("service.name".to_owned(), cfg.service_name.clone())];
        if !cfg.resource_attributes.contains_key("service.version") {
            resource_attrs.push(("service.version".to_owned(), env!("CARGO_PKG_VERSION").to_owned()));
        }
        for (k, v) in &cfg.resource_attributes {
            if k != "service.name" {
                resource_attrs.push((k.clone(), v.clone()));
            }
        }

        let histograms = Arc::new(GenAiHistograms::new(Self::now_unix_nano()));
        let dropped = Arc::new(AtomicU64::new(0));
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel(cfg.max_queue_size);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let exporter = Exporter {
            http,
            traces_url,
            metrics_url,
            headers,
            resource_attrs,
            interval: Duration::from_secs(cfg.export_interval_secs),
            max_batch_size: cfg.max_batch_size,
        };
        tokio::spawn(run_worker(
            rx,
            histograms.clone(),
            dropped.clone(),
            queued_bytes.clone(),
            shutdown_rx,
            exporter,
        ));

        Ok(Arc::new(Self {
            inner: Some(Arc::new(Enabled {
                tx,
                histograms,
                dropped,
                queued_bytes,
                shutdown_tx: Mutex::new(Some(shutdown_tx)),
            })),
        }))
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    pub fn dropped_total(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |e| e.dropped.load(Ordering::Relaxed))
    }

    /// Append the Prometheus drop counter line without inflating `metrics.rs`.
    pub fn write_prometheus(&self, out: &mut String) {
        use std::fmt::Write;
        let _ = writeln!(
            out,
            "# HELP kurokeep_telemetry_dropped_total OTLP telemetry spans or metric batches dropped since process start."
        );
        let _ = writeln!(out, "# TYPE kurokeep_telemetry_dropped_total counter");
        let _ = writeln!(out, "kurokeep_telemetry_dropped_total {}", self.dropped_total());
    }

    /// Outbound W3C `traceparent` + optional `tracestate` for upstream HTTP providers when telemetry
    /// is active or an inbound `traceparent` was inherited.
    pub fn outbound_trace(&self, trace: &TraceContext) -> Option<OutboundTrace> {
        (self.is_enabled() || trace.inherited).then(|| OutboundTrace {
            traceparent: trace.traceparent(),
            tracestate: trace.tracestate.clone(),
        })
    }

    pub(super) fn enabled(&self) -> Option<&Enabled> {
        self.inner.as_deref()
    }

    pub(super) fn enqueue(&self, span: SpanRecord) {
        let Some(inner) = &self.inner else {
            return;
        };
        let bytes = span.approx_bytes();
        if bytes > MAX_QUEUE_BYTES
            || inner
                .queued_bytes
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    let next = cur.checked_add(bytes)?;
                    (next <= MAX_QUEUE_BYTES).then_some(next)
                })
                .is_err()
        {
            inner.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if inner.tx.try_send(span).is_err() {
            release_bytes(&inner.queued_bytes, bytes);
            inner.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Flush queued spans and final metrics synchronously before process exit (up to `grace`).
    pub async fn shutdown(&self, grace: Duration) {
        let Some(inner) = &self.inner else {
            return;
        };
        let tx = inner.shutdown_tx.lock().unwrap_or_else(|p| p.into_inner()).take();
        let Some(tx) = tx else {
            return;
        };
        let deadline = Instant::now() + grace;
        let (ack_tx, ack_rx) = oneshot::channel();
        if tx.send((deadline, ack_tx)).is_ok() {
            let _ = tokio::time::timeout_at(deadline + Duration::from_millis(250), ack_rx).await;
        }
    }
}

fn release_bytes(queued_bytes: &AtomicUsize, bytes: usize) {
    let _ = queued_bytes.try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
        Some(cur.saturating_sub(bytes))
    });
}

impl Exporter {
    async fn post_json(
        &self,
        url: &str,
        body: &serde_json::Value,
        reject_field: &str,
        deadline: Option<Instant>,
    ) -> (bool, u64) {
        let send_and_read = async {
            let Ok(mut resp) = self
                .http
                .post(url)
                .headers(self.headers.clone())
                .json(body)
                .send()
                .await
            else {
                tracing::warn!("OTLP exporter request failed");
                return (false, 0);
            };
            if !resp.status().is_success() {
                tracing::warn!(status = resp.status().as_u16(), "OTLP exporter HTTP failure");
                return (false, 0);
            }
            let mut raw = Vec::new();
            while let Ok(Some(chunk)) = resp.chunk().await {
                let take = MAX_COLLECTOR_RESP_BYTES.saturating_sub(raw.len());
                if take == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..chunk.len().min(take)]);
            }
            let rejected = serde_json::from_slice::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| {
                    let ps = v.get("partialSuccess")?.get(reject_field)?;
                    ps.as_u64()
                        .or_else(|| ps.as_str().and_then(|s| s.parse::<u64>().ok()))
                })
                .unwrap_or(0);
            (true, rejected)
        };
        match deadline {
            Some(dl) => match tokio::time::timeout_at(dl, send_and_read).await {
                Ok(res) => res,
                Err(_) => {
                    tracing::warn!("OTLP exporter shutdown flush timed out");
                    (false, 0)
                }
            },
            None => send_and_read.await,
        }
    }

    async fn flush_spans(
        &self,
        batch: &mut Vec<SpanRecord>,
        dropped: &AtomicU64,
        deadline: Option<Instant>,
    ) -> bool {
        if batch.is_empty() {
            return true;
        }
        let body = encode_traces(&self.resource_attrs, batch);
        let count = batch.len() as u64;
        batch.clear();
        let (ok, rejected) = self
            .post_json(&self.traces_url, &body, "rejectedSpans", deadline)
            .await;
        if !ok {
            dropped.fetch_add(count, Ordering::Relaxed);
            return false;
        }
        if rejected > 0 {
            let rej = rejected.min(count);
            tracing::warn!(rejected = rej, "OTLP collector partially rejected spans");
            dropped.fetch_add(rej, Ordering::Relaxed);
        }
        true
    }

    async fn flush_metrics(
        &self,
        histograms: &GenAiHistograms,
        dropped: &AtomicU64,
        deadline: Option<Instant>,
    ) -> bool {
        let snap = histograms.snapshot();
        let Some(body) = encode_metrics(&self.resource_attrs, &snap, Telemetry::now_unix_nano()) else {
            return true;
        };
        let (ok, rejected) = self
            .post_json(&self.metrics_url, &body, "rejectedDataPoints", deadline)
            .await;
        if !ok {
            dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if rejected > 0 {
            tracing::warn!(rejected, "OTLP collector partially rejected metrics");
            dropped.fetch_add(rejected, Ordering::Relaxed);
        }
        true
    }
}

async fn run_worker(
    mut rx: mpsc::Receiver<SpanRecord>,
    histograms: Arc<GenAiHistograms>,
    dropped: Arc<AtomicU64>,
    queued_bytes: Arc<AtomicUsize>,
    mut shutdown_rx: oneshot::Receiver<ShutdownSignal>,
    exporter: Exporter,
) {
    let mut tick = tokio::time::interval(exporter.interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    let mut batch = Vec::with_capacity(exporter.max_batch_size);
    let mut shutdown_req = None;

    loop {
        tokio::select! {
            maybe_span = rx.recv() => {
                match maybe_span {
                    Some(span) => {
                        release_bytes(&queued_bytes, span.approx_bytes());
                        batch.push(span);
                        while batch.len() < exporter.max_batch_size {
                            match rx.try_recv() {
                                Ok(s) => {
                                    release_bytes(&queued_bytes, s.approx_bytes());
                                    batch.push(s);
                                }
                                Err(_) => break,
                            }
                        }
                        if batch.len() >= exporter.max_batch_size {
                            exporter.flush_spans(&mut batch, &dropped, None).await;
                        }
                    }
                    None => break,
                }
            }
            _ = tick.tick() => {
                exporter.flush_spans(&mut batch, &dropped, None).await;
                exporter.flush_metrics(&histograms, &dropped, None).await;
            }
            res = &mut shutdown_rx => {
                shutdown_req = res.ok();
                break;
            }
        }
    }

    rx.close();
    let (deadline, ack_tx) = match shutdown_req {
        Some((dl, ack)) => (dl, Some(ack)),
        None => (Instant::now() + Duration::from_secs(5), None),
    };
    let mut timed_out = false;
    while Instant::now() < deadline {
        while batch.len() < exporter.max_batch_size {
            match rx.try_recv() {
                Ok(s) => {
                    release_bytes(&queued_bytes, s.approx_bytes());
                    batch.push(s);
                }
                Err(_) => break,
            }
        }
        if batch.is_empty() {
            break;
        }
        if !exporter.flush_spans(&mut batch, &dropped, Some(deadline)).await {
            timed_out = true;
            break;
        }
    }
    if !timed_out && Instant::now() < deadline {
        if !exporter
            .flush_metrics(&histograms, &dropped, Some(deadline))
            .await
        {
            timed_out = true;
        }
    } else if !batch.is_empty() {
        timed_out = true;
    }
    let mut undrained = batch.len() as u64;
    batch.clear();
    while let Ok(s) = rx.try_recv() {
        release_bytes(&queued_bytes, s.approx_bytes());
        undrained = undrained.saturating_add(1);
    }
    if undrained > 0 {
        dropped.fetch_add(undrained, Ordering::Relaxed);
        tracing::warn!(undrained, timed_out, "OTLP exporter discarded spans on shutdown");
    }
    if let Some(ack) = ack_tx {
        let _ = ack.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otlp::AttrValue;

    #[tokio::test]
    async fn queue_enforces_byte_budget_and_releases_on_drop() {
        let (tx, mut rx) = mpsc::channel(64);
        let dropped = Arc::new(AtomicU64::new(0));
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let (stx, _srx) = oneshot::channel();
        let telemetry = Telemetry {
            inner: Some(Arc::new(Enabled {
                tx,
                histograms: Arc::new(GenAiHistograms::new(0)),
                dropped: dropped.clone(),
                queued_bytes: queued_bytes.clone(),
                shutdown_tx: Mutex::new(Some(stx)),
            })),
        };
        let huge = SpanRecord {
            trace: TraceContext::synthetic(),
            name: "s".into(),
            kind: 1,
            start_unix_nano: 0,
            end_unix_nano: 1,
            attributes: vec![("big".into(), AttrValue::Str("x".repeat(MAX_QUEUE_BYTES / 2)))],
            error_code: None,
        };
        telemetry.enqueue(huge.clone());
        assert_eq!(telemetry.dropped_total(), 0);
        telemetry.enqueue(huge.clone());
        assert_eq!(
            telemetry.dropped_total(),
            1,
            "second huge span pushes over 16 MiB cap"
        );

        let popped = rx.try_recv().expect("first span present");
        release_bytes(&queued_bytes, popped.approx_bytes());
        assert_eq!(queued_bytes.load(Ordering::Acquire), 0);
        telemetry.enqueue(huge);
        assert_eq!(telemetry.dropped_total(), 1, "released capacity permits enqueue");
    }
}
