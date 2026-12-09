use std::{future::Future, sync::Arc};

use tokio::sync::watch;

/// Latched process-wide shutdown signal active from process start through graceful drain.
#[derive(Clone)]
pub(crate) struct Shutdown {
    tx: Option<Arc<watch::Sender<bool>>>,
    rx: watch::Receiver<bool>,
}

impl Shutdown {
    /// Install process-wide Ctrl+C / SIGTERM listeners once and latch `true` on first delivery.
    pub(crate) fn install() -> Self {
        let (tx, rx) = watch::channel(false);
        let tx = Arc::new(tx);
        let signal_tx = Arc::clone(&tx);
        tokio::spawn(async move {
            wait_os_signal().await;
            let _ = signal_tx.send(true);
            std::future::pending::<()>().await;
        });
        Self { tx: Some(tx), rx }
    }

    #[cfg(test)]
    pub(crate) fn from_receiver(rx: watch::Receiver<bool>) -> Self {
        Self { tx: None, rx }
    }

    #[cfg(test)]
    pub(crate) fn manual() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Some(Arc::new(tx)),
            rx,
        }
    }

    /// Non-triggering handle for unit tests and non-`serve` commands.
    pub(crate) fn never() -> Self {
        let (_tx, rx) = watch::channel(false);
        Self { tx: None, rx }
    }

    pub(crate) fn trigger(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(true);
        }
    }

    pub(crate) fn is_triggered(&self) -> bool {
        *self.rx.borrow()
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

    pub(crate) fn wait_owned(&self) -> impl Future<Output = ()> + Send + 'static {
        let shutdown = self.clone();
        async move { shutdown.wait().await }
    }
}

async fn wait_os_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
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
