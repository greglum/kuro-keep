//! Scaffolding the HTTP doubles share: a request recorder, serving a router in the background,
//! a streamed response, and reading a listen address from the command line. The doubles reach
//! it as `super::serve`, so a crate that includes a double with `#[path]` (the resources tests)
//! includes this file beside it. It uses only axum, tokio and futures.

// Each double uses part of this file; the tests read what the binary does not.
#![allow(dead_code)]

use std::{
    net::SocketAddr,
    sync::{Mutex, MutexGuard},
};

use axum::{
    Router,
    body::{Body, Bytes},
    http::StatusCode,
    response::{IntoResponse, Response},
    serve::ListenerExt,
};
use tokio::sync::mpsc;

/// Every request a double received, in arrival order.
pub struct Recorder<T> {
    seen: Mutex<Vec<T>>,
}

impl<T> Default for Recorder<T> {
    fn default() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl<T: Clone> Recorder<T> {
    pub fn all(&self) -> Vec<T> {
        self.lock().clone()
    }

    pub fn total(&self) -> usize {
        self.lock().len()
    }

    pub fn push(&self, seen: T) {
        self.lock().push(seen);
    }

    /// A test that panicked while holding the lock leaves the list readable.
    fn lock(&self) -> MutexGuard<'_, Vec<T>> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Serve `app` on `addr` (port 0 for ephemeral) in a background task. Returns the bound address.
pub async fn serve(addr: SocketAddr, app: Router) -> Result<SocketAddr, String> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| e.to_string())?;
    let bound = listener.local_addr().map_err(|e| e.to_string())?;
    // Flush the fixture's small stream chunks without waiting for TCP acknowledgements.
    let listener = listener.tap_io(|stream| {
        if let Err(error) = stream.set_nodelay(true) {
            eprintln!("fixture: could not set TCP_NODELAY: {error}");
        }
    });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(bound)
}

/// A streamed `200` of `content_type` carrying what `rx` receives until its sender drops.
pub fn stream(content_type: &'static str, rx: mpsc::Receiver<Bytes>) -> Response {
    let body = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<_, std::convert::Infallible>(b), rx))
    });
    Response::builder()
        .header("content-type", content_type)
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// The address after `flag` in `args` (such as `--listen 127.0.0.1:9092`), else `default`.
pub fn addr(args: &[String], flag: &str, default: &str) -> Result<SocketAddr, String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map_or(default, |w| w[1].as_str())
        .parse()
        .map_err(|e| format!("invalid {flag}: {e}"))
}

/// Keep a `run` command serving until the process is stopped.
pub async fn forever() -> Result<(), String> {
    std::future::pending().await
}

/// Verified-refused loopback address outside Linux (32768..=60999) and macOS (49152..=65535)
/// ephemeral port ranges so concurrent `127.0.0.1:0` listeners cannot reuse it.
pub fn closed_addr() -> Result<SocketAddr, String> {
    use std::{
        io::ErrorKind,
        net::{Ipv4Addr, TcpStream},
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    const RESERVED_PORTS: &[u16] = &[1, 4, 6, 7, 9, 13, 17, 19, 37, 42, 70, 79, 101, 105, 117, 121];
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    let start = NEXT.fetch_add(1, Ordering::Relaxed) % RESERVED_PORTS.len();
    let (tail, head) = RESERVED_PORTS.split_at(start);
    let ports = head.iter().chain(tail.iter()).copied().chain(29_000..=31_999);
    for port in ports {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        if matches!(
            TcpStream::connect_timeout(&addr, Duration::from_millis(100)),
            Err(e) if e.kind() == ErrorKind::ConnectionRefused
        ) {
            return Ok(addr);
        }
    }
    Err("no closed loopback port found".to_owned())
}
