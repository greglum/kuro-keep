//! Tracked lifecycle owner for `POST /v1/responses` (`stream=true`), draining the
//! output-guarded stream to completion even when the HTTP client disconnects or stalls.

use std::time::Duration;

use axum::response::sse::Event;
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{StreamFold, build_stream};
use crate::model::{ConsumerAbort, StreamAbort};

/// Drains `build_stream` inside `state.tracker`, forwarding SSE events while the client is
/// still attached and continuing to evaluate output guardrails plus commit `store=true`
/// responses after disconnect or stall until completion or `shutdown`.
pub(super) async fn run_response_owner(
    init: StreamFold,
    sse_tx: mpsc::Sender<Event>,
    shutdown: CancellationToken,
    stall: Duration,
    abort: StreamAbort,
) {
    let mut stream = Box::pin(build_stream(init));
    let mut sse_tx = Some(sse_tx);
    loop {
        let mut next_fut = std::pin::pin!(stream.next());
        let next = loop {
            let detached = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                _ = async {
                    if let Some(tx) = sse_tx.as_ref() {
                        tx.closed().await;
                    }
                }, if sse_tx.is_some() => true,
                ev = &mut next_fut => break ev,
            };
            if detached {
                abort.set(ConsumerAbort::ClientDisconnect);
                sse_tx = None;
            }
        };
        let Some(Ok(ev)) = next else {
            break;
        };
        let Some(tx) = sse_tx.as_ref() else {
            continue;
        };
        let detach_reason = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            res = tokio::time::timeout(stall, tx.send(ev)) => match res {
                Ok(Ok(())) => None,
                Ok(Err(_)) => Some(ConsumerAbort::ClientDisconnect),
                Err(_) => Some(ConsumerAbort::SlowClient),
            }
        };
        if let Some(reason) = detach_reason {
            abort.set(reason);
            sse_tx = None;
        }
    }
}
