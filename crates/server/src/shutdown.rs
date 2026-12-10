use std::{
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::watch;

/// Latched process-wide shutdown signal active from process start through graceful drain.
#[derive(Clone)]
pub(crate) struct Shutdown {
    tx: Option<Arc<watch::Sender<bool>>>,
    rx: watch::Receiver<bool>,
    triggered: Arc<AtomicBool>,
    lock_lost: Arc<AtomicBool>,
    serving: Arc<AtomicBool>,
    serve_fence: Arc<OnceLock<kernel::serve_fence::ServeFence>>,
    lock_lost_tx: Option<Arc<watch::Sender<bool>>>,
    lock_lost_rx: watch::Receiver<bool>,
}

impl Shutdown {
    /// Install process-wide Ctrl+C / SIGTERM listeners once and latch `true` on first delivery.
    pub(crate) fn install() -> Self {
        let (tx, rx) = watch::channel(false);
        let (lock_lost_tx, lock_lost_rx) = watch::channel(false);
        let tx = Arc::new(tx);
        let triggered = Arc::new(AtomicBool::new(false));
        let signal_tx = Arc::clone(&tx);
        let signal_flag = Arc::clone(&triggered);
        #[cfg(unix)]
        let signals = UnixSignals {
            sigint: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok(),
            sigterm: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok(),
        };
        tokio::spawn(async move {
            #[cfg(unix)]
            wait_os_signal(signals).await;
            #[cfg(not(unix))]
            wait_os_signal().await;
            signal_flag.store(true, Ordering::Release);
            let _ = signal_tx.send(true);
            std::future::pending::<()>().await;
        });
        Self {
            tx: Some(tx),
            rx,
            triggered,
            lock_lost: Arc::new(AtomicBool::new(false)),
            serving: Arc::new(AtomicBool::new(false)),
            serve_fence: Arc::new(OnceLock::new()),
            lock_lost_tx: Some(Arc::new(lock_lost_tx)),
            lock_lost_rx,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_receiver(rx: watch::Receiver<bool>) -> Self {
        let triggered = Arc::new(AtomicBool::new(*rx.borrow()));
        let (_lock_lost_tx, lock_lost_rx) = watch::channel(false);
        Self {
            tx: None,
            rx,
            triggered,
            lock_lost: Arc::new(AtomicBool::new(false)),
            serving: Arc::new(AtomicBool::new(false)),
            serve_fence: Arc::new(OnceLock::new()),
            lock_lost_tx: None,
            lock_lost_rx,
        }
    }

    #[cfg(test)]
    pub(crate) fn manual() -> Self {
        let (tx, rx) = watch::channel(false);
        let (lock_lost_tx, lock_lost_rx) = watch::channel(false);
        Self {
            tx: Some(Arc::new(tx)),
            rx,
            triggered: Arc::new(AtomicBool::new(false)),
            lock_lost: Arc::new(AtomicBool::new(false)),
            serving: Arc::new(AtomicBool::new(false)),
            serve_fence: Arc::new(OnceLock::new()),
            lock_lost_tx: Some(Arc::new(lock_lost_tx)),
            lock_lost_rx,
        }
    }

    /// Non-triggering handle for unit tests and non-`serve` commands.
    pub(crate) fn never() -> Self {
        let (_tx, rx) = watch::channel(false);
        let (_lock_lost_tx, lock_lost_rx) = watch::channel(false);
        Self {
            tx: None,
            rx,
            triggered: Arc::new(AtomicBool::new(false)),
            lock_lost: Arc::new(AtomicBool::new(false)),
            serving: Arc::new(AtomicBool::new(false)),
            serve_fence: Arc::new(OnceLock::new()),
            lock_lost_tx: None,
            lock_lost_rx,
        }
    }

    #[cfg(test)]
    pub(crate) fn trigger_signal(&self) {
        self.triggered.store(true, Ordering::Release);
        if let Some(tx) = &self.tx {
            let _ = tx.send(true);
        }
    }

    pub(crate) fn trigger_lock_loss(&self) {
        self.lock_lost.store(true, Ordering::Release);
        self.triggered.store(true, Ordering::Release);
        if let Some(tx) = &self.lock_lost_tx {
            let _ = tx.send(true);
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(true);
        }
    }

    pub(crate) fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::Acquire) || *self.rx.borrow()
    }

    pub(crate) fn is_lock_lost(&self) -> bool {
        self.lock_lost.load(Ordering::Acquire)
    }

    pub(crate) fn mark_serving(&self) {
        self.serving.store(true, Ordering::Release);
    }

    pub(crate) fn is_serving(&self) -> bool {
        self.serving.load(Ordering::Acquire)
    }

    pub(crate) fn set_serve_fence(&self, fence: kernel::serve_fence::ServeFence) {
        let _ = self.serve_fence.set(fence);
    }

    pub(crate) fn serve_fence(&self) -> Option<kernel::serve_fence::ServeFence> {
        self.serve_fence.get().copied()
    }

    pub(crate) fn triggered_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.triggered)
    }

    pub(crate) async fn wait(&self) {
        let mut rx = self.rx.clone();
        if *rx.borrow() {
            return;
        }
        if rx.wait_for(|&triggered| triggered).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    pub(crate) async fn wait_lock_loss(&self) {
        if self.is_lock_lost() {
            return;
        }
        let mut rx = self.lock_lost_rx.clone();
        if *rx.borrow() {
            return;
        }
        if rx.wait_for(|&lost| lost).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    pub(crate) fn wait_owned(&self) -> impl Future<Output = ()> + Send + 'static {
        let shutdown = self.clone();
        async move { shutdown.wait().await }
    }
}

#[cfg(unix)]
struct UnixSignals {
    sigint: Option<tokio::signal::unix::Signal>,
    sigterm: Option<tokio::signal::unix::Signal>,
}

#[cfg(unix)]
async fn wait_os_signal(mut signals: UnixSignals) {
    let int_recv = async {
        match &mut signals.sigint {
            Some(s) => {
                s.recv().await;
            }
            None => {
                if tokio::signal::ctrl_c().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        }
    };
    let term_recv = async {
        if let Some(s) = &mut signals.sigterm {
            s.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! { _ = int_recv => {}, _ = term_recv => {} }
}

#[cfg(not(unix))]
async fn wait_os_signal() {
    tokio::signal::ctrl_c().await.ok();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::watch;

    use super::Shutdown;

    #[tokio::test]
    async fn wait_resolves_immediately_when_latched_before_waiting() {
        let (tx, rx) = watch::channel(false);
        let shutdown = Shutdown::from_receiver(rx);
        tx.send(true).expect("latch shutdown");
        assert!(shutdown.is_triggered());
        tokio::time::timeout(Duration::from_millis(50), shutdown.wait())
            .await
            .expect("latched wait resolves immediately");
    }

    #[tokio::test]
    async fn multiple_waiters_resolve_when_triggered_once() {
        let (tx, rx) = watch::channel(false);
        let shutdown = Shutdown::from_receiver(rx);
        let a = tokio::spawn(shutdown.wait_owned());
        let b = tokio::spawn(shutdown.wait_owned());
        tx.send(true).expect("trigger shutdown");
        tokio::time::timeout(Duration::from_millis(200), a)
            .await
            .expect("waiter A finishes")
            .expect("waiter A task ok");
        tokio::time::timeout(Duration::from_millis(200), b)
            .await
            .expect("waiter B finishes")
            .expect("waiter B task ok");
    }

    #[tokio::test]
    async fn dropping_sender_without_true_keeps_wait_pending() {
        let (tx, rx) = watch::channel(false);
        let shutdown = Shutdown::from_receiver(rx);
        drop(tx);
        assert!(!shutdown.is_triggered());
        let res = tokio::time::timeout(Duration::from_millis(30), shutdown.wait()).await;
        assert!(res.is_err());
    }
}
