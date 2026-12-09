use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[tokio::test]
async fn ensure_dirs_honors_pretriggered_cancel() {
    let root = std::env::temp_dir().join(format!(
        "mw-releases-ensure-dirs-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let child = root.join("nested");
    let cancel = tokio::sync::Notify::new();
    let waiter = cancel.notified();
    tokio::pin!(waiter);
    cancel.notify_one();

    let err = super::ensure_dirs(&[&child], Duration::from_secs(5), waiter)
        .await
        .expect_err("pretriggered cancel stops directory setup");
    assert!(err.contains("shutdown"), "{err}");
    assert!(!child.exists());
}

#[tokio::test]
async fn acquire_staging_lock_cancels_while_held_and_succeeds_when_released() {
    let dir = std::env::temp_dir().join(format!(
        "mw-releases-staging-lock-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).expect("create staging dir");

    let holder = super::stage::lock_staging(&dir, false)
        .expect("initial lock call")
        .expect("holder acquires non-blocking lock");
    let cancel = Arc::new(tokio::sync::Notify::new());
    let notify = cancel.clone();
    let waiter = cancel.notified();
    tokio::pin!(waiter);
    let trigger = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        notify.notify_one();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let started = Instant::now();
    let err = super::acquire_staging_lock(&dir, waiter)
        .await
        .expect_err("held lock should cancel cleanly");
    assert!(err.contains("shutdown"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(1));
    trigger.abort();

    drop(holder);
    let acquired = tokio::time::timeout(
        Duration::from_secs(1),
        super::acquire_staging_lock(&dir, std::future::pending()),
    )
    .await
    .expect("acquire completes within timeout")
    .expect("lock succeeds once holder drops");
    drop(acquired);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn run_blocking_under_lock_keeps_staging_lock_until_task_finishes() {
    let dir = std::env::temp_dir().join(format!(
        "mw-releases-blocking-lock-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).expect("create staging dir");
    let lock = Arc::new(
        super::stage::lock_staging(&dir, false)
            .expect("lock staging")
            .expect("acquire staging lock"),
    );
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let cancel = Arc::new(tokio::sync::Notify::new());
    let notify = cancel.clone();
    let trigger = tokio::spawn(async move {
        let _ = started_rx.await;
        notify.notify_one();
    });
    let waiter = cancel.notified();
    tokio::pin!(waiter);
    let err = super::run_blocking_under_lock(
        &lock,
        tokio::time::Instant::now() + Duration::from_secs(10),
        waiter,
        move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        },
    )
    .await
    .expect_err("cancel returns promptly");
    assert!(err.contains("shutdown"), "{err}");
    let _ = trigger.await;
    drop(lock);

    assert!(
        super::stage::lock_staging(&dir, false)
            .expect("contend check while task active")
            .is_none(),
        "staging lock must stay held while in-flight blocking task runs"
    );

    let _ = release_tx.send(());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        if let Some(reacquired) = super::stage::lock_staging(&dir, false).expect("post-task lock check") {
            drop(reacquired);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "staging lock never released after blocking task exited"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn run_blocking_under_lock_does_not_start_work_when_cancelled_or_expired() {
    let dir = std::env::temp_dir().join(format!(
        "mw-releases-no-queued-delete-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).expect("create staging dir");
    let lock = Arc::new(
        super::stage::lock_staging(&dir, false)
            .expect("lock staging")
            .expect("acquire staging lock"),
    );

    let ran = Arc::new(AtomicBool::new(false));
    let ran_cancel = Arc::clone(&ran);
    let cancel = tokio::sync::Notify::new();
    let waiter = cancel.notified();
    tokio::pin!(waiter);
    cancel.notify_one();
    let err = super::run_blocking_under_lock(
        &lock,
        tokio::time::Instant::now() + Duration::from_secs(10),
        waiter,
        move || {
            ran_cancel.store(true, Ordering::SeqCst);
        },
    )
    .await
    .expect_err("cancelled work must not run");
    assert!(err.contains("shutdown"), "{err}");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!ran.load(Ordering::SeqCst));

    let ran_expired = Arc::clone(&ran);
    let expired = tokio::time::Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("expired instant");
    let err = super::run_blocking_under_lock(&lock, expired, std::future::pending(), move || {
        ran_expired.store(true, Ordering::SeqCst);
    })
    .await
    .expect_err("expired work must not run");
    assert!(err.contains("timed out"), "{err}");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!ran.load(Ordering::SeqCst));

    drop(lock);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn run_recovery_step_expires_on_deadline() {
    let err = super::run_recovery_step(
        tokio::time::Instant::now() + Duration::from_millis(20),
        std::future::pending(),
        std::future::pending::<Result<(), &str>>(),
    )
    .await
    .expect_err("deadline stops stalled recovery step");
    assert!(err.contains("timed out"), "{err}");
}

#[test]
fn queued_blocking_work_skips_execution_after_deadline_even_before_abort_flag() {
    let aborted = AtomicBool::new(false);
    let expired = std::time::Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("expired std instant");
    let mut direct_ran = false;
    let out = super::run_if_before_deadline(&aborted, expired, || {
        direct_ran = true;
    });
    assert!(matches!(out, super::BlockingOutcome::TimedOut));
    assert!(
        !direct_ran,
        "worker deadline guard must skip work before abort flag flips"
    );

    let dir = std::env::temp_dir().join(format!(
        "mw-releases-queued-timeout-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).expect("create staging dir");
    let lock = Arc::new(
        super::stage::lock_staging(&dir, false)
            .expect("lock staging")
            .expect("acquire staging lock"),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("single blocking thread runtime");
    let ran_queued = Arc::new(AtomicBool::new(false));
    let ran_flag = Arc::clone(&ran_queued);
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

    rt.block_on(async {
        let busy = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        let _ = started_rx.await;

        let err = super::run_blocking_under_lock(
            &lock,
            tokio::time::Instant::now() + Duration::from_millis(50),
            std::future::pending(),
            move || {
                ran_flag.store(true, Ordering::SeqCst);
            },
        )
        .await
        .expect_err("queued work must time out while pool is busy");
        assert!(err.contains("timed out"), "{err}");

        let _ = release_tx.send(());
        let _ = busy.await;
        let _ = tokio::task::spawn_blocking(|| {}).await;
    });
    assert!(
        !ran_queued.load(Ordering::SeqCst),
        "queued task started after deadline must not execute work"
    );

    drop(lock);
    let _ = std::fs::remove_dir_all(&dir);
}
