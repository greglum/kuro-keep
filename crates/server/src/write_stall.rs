//! A per-connection write stall limit. When a client stops reading (a zero TCP window), hyper
//! stops polling the response body and waits on the socket's flush instead, so no timeout inside
//! a body stream ever runs: the connection, the body and whatever it holds (an app file's open
//! descriptor, a generate stream's receiver) would stay until the peer goes away. This wraps each
//! accepted socket so a write that makes no progress for `stall` fails the connection, which
//! drops the body. The clock runs only while a write is pending, so idle keep-alive connections
//! are untouched; a download is kept only while the socket accepts more bytes within `stall`. A
//! full socket wakes a writer only once much of its queue drains, so behind Caddy (large loopback
//! buffers) a client reading slower than roughly 30 KB/s can be cut at 60 s, as nginx's
//! `send_timeout` would. HTTP/1 only in effect (Caddy speaks HTTP/1.1 to the upstream); an
//! HTTP/2 stream stalled by flow control has no pending socket write.

use std::{
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    time::Sleep,
};

pub struct StallListener {
    inner: TcpListener,
    stall: Duration,
}

impl StallListener {
    pub fn new(inner: TcpListener, stall: Duration) -> Self {
        Self { inner, stall }
    }
}

impl axum::serve::Listener for StallListener {
    type Io = StallIo;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (StallIo, SocketAddr) {
        let (io, addr) = axum::serve::Listener::accept(&mut self.inner).await;
        let io = StallIo {
            io,
            stall: self.stall,
            timer: None,
        };
        (io, addr)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

pub struct StallIo {
    io: TcpStream,
    stall: Duration,
    /// Armed when a write first returns `Pending`, cleared by any write that completes.
    timer: Option<Pin<Box<Sleep>>>,
}

impl StallIo {
    fn bound<T>(&mut self, cx: &mut Context<'_>, polled: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if polled.is_ready() {
            self.timer = None;
            return polled;
        }
        let stall = self.stall;
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(stall)));
        ready!(timer.as_mut().poll(cx));
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the client stopped reading the response",
        )))
    }
}

impl AsyncRead for StallIo {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl AsyncWrite for StallIo {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let polled = Pin::new(&mut me.io).poll_write(cx, buf);
        me.bound(cx, polled)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let polled = Pin::new(&mut me.io).poll_write_vectored(cx, bufs);
        me.bound(cx, polled)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let polled = Pin::new(&mut me.io).poll_flush(cx);
        me.bound(cx, polled)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let polled = Pin::new(&mut me.io).poll_shutdown(cx);
        me.bound(cx, polled)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::time::Duration;

    use axum::{Router, body::Body, routing::get, serve::ListenerExt};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::oneshot,
    };

    use super::StallListener;

    static ZEROS: [u8; 1 << 20] = [0; 1 << 20];

    /// Tells the test when the server dropped the response body.
    struct Signal(Option<oneshot::Sender<()>>);

    impl Drop for Signal {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    /// A body of `mib` MiB that signals when it is dropped.
    fn body(mib: usize, dropped: Option<oneshot::Sender<()>>) -> Body {
        let signal = Signal(dropped);
        let chunks = (0..mib).map(move |_| {
            let _keep = &signal;
            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(&ZEROS))
        });
        Body::from_stream(futures::stream::iter(chunks))
    }

    /// Short, so the tests run quickly; the paced reader's pauses stay far below it.
    const STALL: Duration = Duration::from_millis(300);

    async fn get_request(addr: std::net::SocketAddr, path: &str) -> TcpStream {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nhost: t\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        s
    }

    /// A client that stops reading loses the connection and the server drops the body, while a
    /// client that reads gets all of it.
    #[tokio::test]
    async fn a_client_that_stops_reading_is_cut_off() {
        let (tx, dropped) = oneshot::channel();
        let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
        let app = Router::new()
            // Far more than the loopback socket buffers hold, so the writes block.
            .route(
                "/stuck",
                get(move || async move { body(1024, tx.lock().unwrap().take()) }),
            )
            .route("/read", get(|| async { body(8, None) }));
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let listener = StallListener::new(tcp, STALL).tap_io(|_| {});
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let stuck = get_request(addr, "/stuck").await;
        tokio::time::timeout(Duration::from_secs(10), dropped)
            .await
            .expect("the stalled response was not cut off")
            .unwrap();
        drop(stuck);

        let mut reader = get_request(addr, "/read").await;
        let mut got = 0usize;
        let mut buf = vec![0u8; 64 * 1024];
        while got < 8 << 20 {
            let n = tokio::time::timeout(Duration::from_secs(10), reader.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_ne!(n, 0, "the reading client was cut off after {got} bytes");
            got += n;
        }
    }

    /// A client that pauses but keeps reading keeps the connection: each write that completes
    /// restarts the stall clock, so pauses shorter than the stall never add up to a cut-off. (The
    /// reader still drains about 10 MB/s between pauses: a full socket wakes the writer only once
    /// much of its queue drains, so a far slower reader can be cut, as the module notes.)
    #[tokio::test]
    async fn a_reader_that_pauses_but_keeps_reading_is_not_cut_off() {
        // Far more than the socket buffers hold, so the server's writes stay pending throughout.
        let app = Router::new().route("/paced", get(|| async { body(16, None) }));
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let listener = StallListener::new(tcp, STALL).tap_io(|_| {});
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut reader = get_request(addr, "/paced").await;
        let mut got = 0usize;
        let mut buf = vec![0u8; 64 * 1024];
        // Two stalls' time of 512 KiB reads 50 ms apart, then the rest at full speed.
        let paced_until = tokio::time::Instant::now() + 2 * STALL;
        let mut since_pause = 0usize;
        while got < 16 << 20 {
            let n = tokio::time::timeout(Duration::from_secs(10), reader.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_ne!(n, 0, "the paced reader was cut off after {got} bytes");
            got += n;
            since_pause += n;
            if since_pause >= 512 << 10 && tokio::time::Instant::now() < paced_until {
                since_pause = 0;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}
