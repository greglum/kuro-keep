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
