//! A release upload body that stalls, outlives its deadline, breaks, or whose client leaves
//! mid-body: each leaves staging empty, records the expected row (a `rejected` row without a
//! release id, or none for a cancel), and a re-upload of the same release id is accepted.

#![allow(clippy::unwrap_used)]

mod support;

use std::time::Duration;

use axum::{body::Bytes, http::StatusCode};
use support::{Env, env_with, release, unique};
use tokio::sync::mpsc;

type Chunk = Result<Bytes, std::io::Error>;

/// One idle second; the whole-body deadline is three (the compressed limit at 1 MiB/s).
async fn small_limits(app: &str) -> Env {
    env_with(&[(app, "public")], |l| {
        l.request_timeout_secs = 1;
        l.upload_compressed_bytes = 3 << 20;
    })
    .await
}

fn site(app: &str) -> Vec<u8> {
    release(app, "v1", &[("index.html", b"<html>v1</html>")])
}

/// An upload whose body the test feeds through `tx`.
fn streamed(e: &Env, app: &str) -> (mpsc::Sender<Chunk>, impl Future<Output = support::Reply>) {
    let (tx, rx) = mpsc::channel::<Chunk>(1);
    let stream = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) });
    (tx, e.upload_body(app, axum::body::Body::from_stream(stream)))
}

/// The upload and its feed, failing in ten seconds if the server never ends the upload: with a
/// limit gone, the feed below would run forever and stall the suite instead of failing it.
async fn ended<T>(both: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), both)
        .await
        .expect("the server did not end the upload")
}

fn staging_entries(e: &Env) -> usize {
    std::fs::read_dir(&e.kernel.config.staging_dir).unwrap().count()
}

/// Every release row for `app`: (state, release_id, reason).
async fn rows(e: &Env, app: &str) -> Vec<(String, Option<String>, Option<String>)> {
    sqlx::query_as("SELECT state, release_id, reason FROM releases WHERE app_id = $1")
        .bind(app)
        .fetch_all(&e.kernel.db)
        .await
        .unwrap()
}

/// The failed upload answered 422 with `reason`, left staging empty and one rejected row with
/// no release id, and the same release id still uploads.
async fn rejected_then_reuploads(e: &Env, app: &str, reply: &support::Reply, reason: &str) {
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", reply.body);
    assert_eq!(reply.json()["error"]["message"], reason);
    assert_eq!(staging_entries(e), 0, "staging is empty");
    assert_eq!(
        rows(e, app).await,
        [("rejected".to_owned(), None, Some(reason.to_owned()))]
    );
    let again = e.upload(app, site(app)).await;
    assert_eq!(again.status, StatusCode::CREATED, "{:?}", again.body);
}

#[tokio::test]
async fn a_body_that_stops_arriving_is_rejected_after_the_idle_limit() {
    let app = unique("i");
    let e = small_limits(&app).await;
    let archive = site(&app);
    let (tx, upload) = streamed(&e, &app);
    let feed = async {
        tx.send(Ok(archive[..100].to_vec().into())).await.unwrap();
        // Hold the body open, sending nothing, until the server gives up.
        tx.closed().await;
    };
    let (reply, ()) = ended(async { tokio::join!(upload, feed) }).await;
    rejected_then_reuploads(&e, &app, &reply, "the upload stalled").await;
}

#[tokio::test]
async fn a_body_still_trickling_at_the_deadline_is_rejected() {
    let app = unique("d");
    let e = small_limits(&app).await;
    let (tx, upload) = streamed(&e, &app);
    let feed = async {
        // Each byte comes inside the idle limit, so only the whole-body deadline can end it.
        while tx.send(Ok(Bytes::from_static(b"x"))).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    let (reply, ()) = ended(async { tokio::join!(upload, feed) }).await;
    rejected_then_reuploads(&e, &app, &reply, "the upload took longer than 3 seconds").await;
}

#[tokio::test]
async fn a_body_that_breaks_midway_is_rejected() {
    let app = unique("b");
    let e = small_limits(&app).await;
    let archive = site(&app);
    let (tx, upload) = streamed(&e, &app);
    let feed = async {
        tx.send(Ok(archive[..100].to_vec().into())).await.unwrap();
        let broken = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        let _ = tx.send(Err(broken)).await;
    };
    let (reply, ()) = ended(async { tokio::join!(upload, feed) }).await;
    rejected_then_reuploads(&e, &app, &reply, "the upload was interrupted").await;
}

#[tokio::test]
async fn a_client_that_leaves_mid_body_leaves_nothing_behind() {
    let app = unique("c");
    let e = small_limits(&app).await;
    let archive = site(&app);
    let (tx, upload) = streamed(&e, &app);
    let mut upload = Box::pin(upload);
    tx.send(Ok(archive[..100].to_vec().into())).await.unwrap();
    // Drive the upload until the server has written the first chunk to its archive file.
    let started = async {
        loop {
            let written = std::fs::read_dir(&e.kernel.config.staging_dir)
                .unwrap()
                .flatten()
                .any(|f| f.metadata().is_ok_and(|m| m.len() > 0));
            if written {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        r = &mut upload => panic!("the upload ended early: {:?}", r.body),
        () = started => {}
    }
    // What hyper does when the client disconnects: the request future is dropped.
    drop(upload);
    drop(tx);
    assert_eq!(staging_entries(&e), 0, "staging is empty");
    assert!(
        rows(&e, &app).await.is_empty(),
        "a cancelled upload records no row"
    );
    let again = e.upload(&app, site(&app)).await;
    assert_eq!(again.status, StatusCode::CREATED, "{:?}", again.body);
}
