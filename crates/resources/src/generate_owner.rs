//! Stream owner task for `generate`: dispatch queueing, continuation chain revalidation,
//! provider stream driving with client-disconnect draining, and confirmed ledger settlement.

use std::time::Duration;

use futures::StreamExt;
use kernel::Code;
use tokio::{sync::mpsc, time::sleep_until};
use tokio_util::sync::CancellationToken;

use crate::{
    accounting::request_input_bound,
    ledger::{self, End, Terminal},
    model::{ConsumerAbort, GenerateRequest, Native, ProviderEvent, StreamAbort, StreamMsg, TokenBreakdown},
    paid::{self, Ticket},
    requests,
    routing::health::{HalfOpenProbeGuard, HealthEpoch, TargetHealth},
    state::State,
};

// Exceed the 5s control-DB pool `acquire_timeout` so pool saturation during Drain evaluation
// fails with `GuardrailError` (`unavailable`) instead of timing out as `SlowClient`.
const MIN_DRAIN_ACK_TIMEOUT: Duration = Duration::from_secs(10);

enum SendErr {
    Closed,
    Stalled,
}

async fn send(state: &State, tx: &mpsc::Sender<StreamMsg>, msg: StreamMsg) -> Result<(), SendErr> {
    match tokio::time::timeout(state.stall, tx.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(SendErr::Closed),
        Err(_) => Err(SendErr::Stalled),
    }
}

async fn emit_release_error(state: &State, tx: &mpsc::Sender<StreamMsg>, released: paid::ReleaseOutcome) {
    if released.confirmed {
        let _ = send(
            state,
            tx,
            StreamMsg::Usage {
                usage_json: Terminal::NoCharge.usage(),
                input_tokens: None,
                output_tokens: None,
                breakdown: TokenBreakdown::default(),
            },
        )
        .await;
    }
    let _ = send(
        state,
        tx,
        StreamMsg::Error {
            code: released.code.as_str(),
            no_charge: released.confirmed,
        },
    )
    .await;
}

pub(crate) struct StreamOwnerArgs {
    pub ticket: Ticket,
    pub req: GenerateRequest,
    pub start: serde_json::Value,
    pub tx: mpsc::Sender<StreamMsg>,
    pub pre_dispatch_cancel: Option<CancellationToken>,
    pub chain_guard: Option<crate::responses_gateway::store::ResponseChainGuard>,
    pub probe_guard: Option<HalfOpenProbeGuard>,
    pub abort: StreamAbort,
}

/// The owner: dispatch, stream, then record the terminal state exactly once.
pub(crate) async fn own_stream(state: State, args: StreamOwnerArgs) {
    let StreamOwnerArgs {
        ticket: t,
        req,
        start,
        tx,
        pre_dispatch_cancel,
        chain_guard,
        probe_guard,
        abort,
    } = args;
    let db = &state.kernel.db;
    let id = t.request_id;
    let timer = crate::telemetry::record::ChatTimer::start(&req);
    // A client already gone (or leaving while queued or while dispatch intent commits) triggers
    // a release attempt before `start` is emitted or the provider is called.
    let gone = async {
        match pre_dispatch_cancel.as_ref() {
            Some(tok) => tokio::select! {
                _ = tx.closed() => {}
                _ = tok.cancelled() => {}
            },
            None => tx.closed().await,
        }
    };
    let slot = match paid::dispatch(&state, &t, gone).await {
        Ok(slot) => slot,
        Err(released) => {
            state
                .telemetry
                .record_chat_drop(&t, &timer, released.outcome, released.confirmed);
            let _ = send(&state, &tx, StreamMsg::Start(start)).await;
            emit_release_error(&state, &tx, released).await;
            return;
        }
    };
    if let Some(guard) = chain_guard.as_ref()
        && let Err(err_code) = crate::responses_gateway::store::revalidate_chain_at_dispatch(db, guard).await
    {
        drop(slot);
        let released = paid::release(&state, id, err_code, "pre_dispatch_revoked").await;
        state
            .telemetry
            .record_chat_drop(&t, &timer, released.outcome, released.confirmed);
        emit_release_error(&state, &tx, released).await;
        return;
    }
    let start_err = send(&state, &tx, StreamMsg::Start(start)).await.err();
    if start_err.is_some()
        || pre_dispatch_cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    {
        drop(slot);
        let outcome = match start_err {
            Some(SendErr::Stalled) => "slow_client",
            _ => "client_disconnect",
        };
        let released = paid::release(&state, id, Code::Unavailable, outcome).await;
        state
            .telemetry
            .record_chat_drop(&t, &timer, released.outcome, released.confirmed);
        return;
    }
    let bound = (request_input_bound(&req), i64::from(req.max_tokens));
    let upstream_started = std::time::Instant::now();
    let Driven {
        usage,
        end,
        target_fault,
        mut client,
        deltas,
        native,
        ttft_secs,
    } = drive(&state, &t, req, &tx, timer.started).await;
    record_target_health(
        &state.target_health,
        &t.resource_id,
        &t.health_epoch,
        end,
        target_fault,
        probe_guard,
        upstream_started.elapsed(),
    );
    drop(slot);
    if end == End::Done && client.is_none() {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        match send(&state, &tx, StreamMsg::Drain(ack_tx)).await {
            Ok(()) => {
                tokio::select! {
                    biased;
                    _ = state.shutdown.cancelled() => client = Some(End::Shutdown),
                    res = tokio::time::timeout(state.stall.max(MIN_DRAIN_ACK_TIMEOUT), ack_rx) => match res {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => client = Some(End::Disconnected),
                        Err(_) => client = Some(End::SlowClient),
                    }
                }
            }
            Err(SendErr::Closed) => client = Some(End::Disconnected),
            Err(SendErr::Stalled) => client = Some(End::SlowClient),
        }
    }
    let breakdown = native.token_breakdown();
    // Consumer/owner abort reasons override `end`, matching `client` precedence on non-owner streams.
    let effective_client = match abort.get() {
        ConsumerAbort::ContentFilter => Some(End::ContentFilter),
        ConsumerAbort::GuardrailError => Some(End::GuardrailError),
        ConsumerAbort::UpstreamFailed => Some(End::UpstreamAborted),
        ConsumerAbort::SlowClient => Some(End::SlowClient),
        ConsumerAbort::ClientDisconnect => Some(End::Disconnected),
        ConsumerAbort::None => client,
    };
    let reason = effective_client.unwrap_or(end);
    let terminal = end.terminal(usage, deltas == 0, reason, bound, t.model.pricing, breakdown);
    let finish = ledger::finish_and_record(db, &state.metrics, id, terminal).await;
    let settlement_confirmed = finish.confirmed;
    let outcome = if effective_client.is_none() && !settlement_confirmed {
        Code::Unavailable.as_str()
    } else {
        reason.outcome()
    };
    requests::finish_native(db, &state.metrics, id, outcome, native.finish_reason.as_deref()).await;
    let commit = crate::telemetry::record::BillingCommit::FromLedger {
        proposed: &terminal,
        transition: finish.transition.as_ref(),
        confirmed: settlement_confirmed,
        provider_usage: usage,
    };
    state
        .telemetry
        .record_chat(&t, &timer, ttft_secs, commit, native.normalized(), outcome);
    if client.is_some() {
        return;
    }
    if !settlement_confirmed {
        let _ = send(
            &state,
            &tx,
            StreamMsg::Error {
                code: Code::Unavailable.as_str(),
                no_charge: false,
            },
        )
        .await;
        return;
    }
    let (input_tokens, output_tokens, reported_breakdown) = match terminal {
        Terminal::Settled { input, output, .. } => (
            Some(input),
            Some(output),
            breakdown.clamp_to_totals(input, output),
        ),
        _ => (None, None, TokenBreakdown::default()),
    };
    let mut usage_json = terminal.usage();
    let native_json = native.to_json();
    if let Some(n) = &native_json {
        usage_json["native"] = n.clone();
    }
    if send(
        &state,
        &tx,
        StreamMsg::Usage {
            usage_json,
            input_tokens,
            output_tokens,
            breakdown: reported_breakdown,
        },
    )
    .await
    .is_ok()
    {
        let last = match end {
            End::Done => StreamMsg::Done {
                finish_reason: native.normalized(),
                native: native_json,
            },
            other => StreamMsg::Error {
                code: other.outcome(),
                no_charge: matches!(terminal, Terminal::NoCharge),
            },
        };
        let _ = send(&state, &tx, last).await;
    }
}

fn record_target_health(
    health: &TargetHealth,
    resource_id: &str,
    health_epoch: &HealthEpoch,
    end: End,
    target_fault: bool,
    mut probe_guard: Option<HalfOpenProbeGuard>,
    elapsed: std::time::Duration,
) {
    let now = std::time::Instant::now();
    match end {
        End::Done => {
            if health.record_success_for_epoch(resource_id, health_epoch, elapsed.as_secs_f64() * 1000.0, now)
                && let Some(guard) = probe_guard.as_mut()
            {
                guard.disarm();
            }
        }
        End::Failed { .. } if !target_fault => {
            // Caller-caused 4xx validation rejections leave circuit health untouched and release
            // any held half-open probe slot without burning the 30-second probe window.
            drop(probe_guard);
        }
        End::Failed { .. } | End::EndedEarly | End::Deadline => {
            if health.record_failure_for_epoch(resource_id, health_epoch, now)
                && let Some(guard) = probe_guard.as_mut()
            {
                guard.disarm();
            }
        }
        End::Disconnected
        | End::SlowClient
        | End::ContentFilter
        | End::GuardrailError
        | End::UpstreamAborted
        | End::Shutdown => {
            drop(probe_guard);
        }
    }
}

/// What the provider stream did, and whether the client left first.
struct Driven {
    usage: Option<(i64, i64)>,
    /// How the provider stream ended (never `Disconnected` or `SlowClient`).
    end: End,
    /// True when an upstream/transport failure should count against target circuit health.
    target_fault: bool,
    /// `Disconnected` or `SlowClient` once the client stopped taking events.
    client: Option<End>,
    deltas: usize,
    native: Native,
    ttft_secs: Option<f64>,
}

/// Stream the provider's answer to the client. When the client leaves or stops reading, nothing
/// more is sent, but the provider is still read until it ends or the deadline passes: many
/// providers report usage only at the end, and the ledger must record what was billed.
async fn drive(
    state: &State,
    t: &Ticket,
    req: GenerateRequest,
    tx: &mpsc::Sender<StreamMsg>,
    started: std::time::Instant,
) -> Driven {
    let mut out = Driven {
        usage: None,
        end: End::EndedEarly,
        target_fault: true,
        client: None,
        deltas: 0,
        native: Native::default(),
        ttft_secs: None,
    };
    let call = t.provider.generate(req);
    tokio::pin!(call);
    let mut stream = loop {
        tokio::select! {
            _ = tx.closed(), if out.client.is_none() => out.client = Some(End::Disconnected),
            r = &mut call => match r {
                Ok(s) => break s,
                Err(e) => {
                    out.end = End::Failed { no_charge: e.no_charge_proof };
                    out.target_fault = e.target_fault;
                    return out;
                }
            },
            _ = sleep_until(t.deadline) => {
                out.end = End::Deadline;
                return out;
            }
            _ = state.shutdown.cancelled() => {
                out.end = End::Shutdown;
                return out;
            }
        }
    };
    loop {
        let next = tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => None,
            _ = tx.closed(), if out.client.is_none() => {
                out.client = Some(End::Disconnected);
                continue;
            }
            _ = sleep_until(t.deadline) => {
                out.end = End::Deadline;
                return out;
            }
            ev = stream.next() => Some(ev),
        };
        let Some(next) = next else {
            out.end = End::Shutdown;
            return out;
        };
        match next {
            Some(Ok(ProviderEvent::Delta(text))) => {
                if out.ttft_secs.is_none() {
                    out.ttft_secs = Some(started.elapsed().as_secs_f64());
                }
                out.deltas += 1;
                if out.client.is_none() {
                    match send(state, tx, StreamMsg::Delta(text)).await {
                        Ok(()) => {}
                        Err(SendErr::Closed) => out.client = Some(End::Disconnected),
                        Err(SendErr::Stalled) => out.client = Some(End::SlowClient),
                    }
                }
            }
            Some(Ok(ProviderEvent::ToolCallDelta(delta))) => {
                if out.ttft_secs.is_none() {
                    out.ttft_secs = Some(started.elapsed().as_secs_f64());
                }
                out.deltas += 1;
                if out.client.is_none() {
                    match send(state, tx, StreamMsg::ToolCallDelta(delta)).await {
                        Ok(()) => {}
                        Err(SendErr::Closed) => out.client = Some(End::Disconnected),
                        Err(SendErr::Stalled) => out.client = Some(End::SlowClient),
                    }
                }
            }
            // Not output: no time to first token, no delta count.
            Some(Ok(ProviderEvent::InvalidSignature(index))) => {
                if out.client.is_none() {
                    match send(state, tx, StreamMsg::InvalidSignature(index)).await {
                        Ok(()) => {}
                        Err(SendErr::Closed) => out.client = Some(End::Disconnected),
                        Err(SendErr::Stalled) => out.client = Some(End::SlowClient),
                    }
                }
            }
            Some(Ok(ProviderEvent::Usage { input, output })) => out.usage = Some((input, output)),
            Some(Ok(ProviderEvent::Native(n))) => out.native.merge(n),
            Some(Ok(ProviderEvent::Done)) => {
                out.end = End::Done;
                return out;
            }
            Some(Err(e)) => {
                out.end = End::Failed {
                    no_charge: e.no_charge_proof,
                };
                out.target_fault = e.target_fault;
                return out;
            }
            None => return out,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::routing::health::{ProbeClaim, TargetHealth};

    #[test]
    fn record_target_health_covers_all_end_outcomes_and_probe_release() {
        let cases = [
            (End::Done, true, "closed", true),
            (End::Failed { no_charge: false }, false, "half_open", false),
            (End::Failed { no_charge: false }, true, "open", true),
            (End::EndedEarly, true, "open", true),
            (End::Deadline, true, "open", true),
            (End::Disconnected, true, "half_open", false),
            (End::SlowClient, true, "half_open", false),
            (End::GuardrailError, true, "half_open", false),
            (End::Shutdown, true, "half_open", false),
        ];
        assert_eq!(End::ContentFilter.reason(), "content_filter");
        assert_eq!(End::ContentFilter.outcome(), "content_filter");
        assert_eq!(End::GuardrailError.reason(), "guardrail_error");
        assert_eq!(End::GuardrailError.outcome(), "unavailable");
        assert_eq!(End::UpstreamAborted.reason(), "upstream_failed");
        assert_eq!(End::UpstreamAborted.outcome(), "upstream_failed");
        for (end, target_fault, expected_state, consumes_half_open) in cases {
            let health = TargetHealth::new();
            health.trip_half_open_for_test("tgt");
            let now = std::time::Instant::now();
            assert_eq!(health.state_name("tgt", now), "half_open");
            let guard = match health.try_claim_probe("tgt", now) {
                ProbeClaim::Claimed(g) => g,
                other => panic!("expected Claimed for {end:?}, got {other:?}"),
            };
            let epoch = health.begin_attempt("tgt");
            record_target_health(
                &health,
                "tgt",
                &epoch,
                end,
                target_fault,
                Some(guard),
                Duration::from_millis(25),
            );
            let after = std::time::Instant::now();
            assert_eq!(health.state_name("tgt", after), expected_state, "end={end:?}");
            let reclaim = health.try_claim_probe("tgt", after);
            if consumes_half_open {
                assert!(
                    matches!(reclaim, ProbeClaim::NotNeeded),
                    "end={end:?} got {reclaim:?}"
                );
            } else {
                assert!(
                    matches!(reclaim, ProbeClaim::Claimed(_)),
                    "end={end:?} must release half-open probe immediately, got {reclaim:?}"
                );
            }
        }

        // Rejected epoch writes release the probe slot and never touch post-reset health or EWMA.
        let ms = Duration::from_millis(5);
        for end in [End::Done, End::Failed { no_charge: false }] {
            let h = TargetHealth::new();
            h.trip_half_open_for_test("tgt");
            let ProbeClaim::Claimed(g) = h.try_claim_probe("tgt", std::time::Instant::now()) else {
                panic!("expected Claimed for {end:?}");
            };
            let wrong = h.begin_attempt("other");
            record_target_health(&h, "tgt", &wrong, end, true, Some(g), ms);
            let after = std::time::Instant::now();
            assert_eq!(h.state_name("tgt", after), "half_open");
            assert!(matches!(h.try_claim_probe("tgt", after), ProbeClaim::Claimed(_)));
        }

        let health = TargetHealth::new();
        health.record_success("tgt", 40.0, std::time::Instant::now());
        let old = health.begin_attempt("tgt");
        health.reset("tgt");
        for _ in 0..3 {
            record_target_health(
                &health,
                "tgt",
                &old,
                End::Failed { no_charge: false },
                true,
                None,
                ms,
            );
        }
        record_target_health(&health, "tgt", &old, End::Done, false, None, ms);
        let now = std::time::Instant::now();
        assert_eq!(health.state_name("tgt", now), "closed");
        assert!(health.ewma_ms("tgt").is_none());
        let snap = health.snapshot(now);
        assert_eq!((snap.len(), snap[0].consecutive_failures), (1, 0));
    }
}
