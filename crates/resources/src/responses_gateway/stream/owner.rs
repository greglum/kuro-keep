//! Tracked lifecycle owner for `POST /v1/responses` (`stream=true`), draining the
//! output-guarded stream to completion even when the HTTP client disconnects or stalls.

use std::time::Duration;

use axum::response::sse::Event;
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{StreamFold, build_stream};

/// Drains `build_stream` inside `state.tracker`, forwarding SSE events while the client is
/// still attached and continuing to evaluate output guardrails plus commit `store=true`
/// responses after disconnect or stall until completion or `shutdown`.
pub(super) async fn run_response_owner(
    init: StreamFold,
    sse_tx: mpsc::Sender<Event>,
    shutdown: CancellationToken,
    stall: Duration,
) {
    let mut stream = Box::pin(build_stream(init));
    let mut sse_tx = Some(sse_tx);
    loop {
        let next = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            ev = stream.next() => ev,
        };
        let Some(Ok(ev)) = next else {
            break;
        };
        let Some(tx) = sse_tx.as_ref() else {
            continue;
        };
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = tokio::time::timeout(stall, tx.send(ev)) => {
                if !matches!(res, Ok(Ok(()))) {
                    sse_tx = None;
                }
            }
        }
    }
}
