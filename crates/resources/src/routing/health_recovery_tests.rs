use std::time::{Duration, Instant};

use super::{
    RouteStrategy,
    health::{ProbeClaim, TargetHealth},
    runtime::order_targets,
};

const COOLDOWN: Duration = Duration::from_secs(30);
const TRIP_FAILURES: u32 = 3;
const MAX_TRACKED: usize = 4_096;

#[test]
fn ewma_starts_at_the_sample_then_uses_alpha() {
    let health = TargetHealth::new();
    let now = Instant::now();
    health.record_success("m", 100.0, now);
    assert_eq!(health.ewma_ms("m"), Some(100.0));
    health.record_success("m", 60.0, now);
    assert_eq!(health.ewma_ms("m"), Some(90.0));
    let snap = health.snapshot(now);
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].total_successes, 2);
    assert_eq!(snap[0].state, "closed");
}

#[test]
fn three_failures_open_for_thirty_seconds_then_half_open_and_close() {
    let health = TargetHealth::new();
    let t0 = Instant::now();
    health.record_failure("m", t0);
    health.record_failure("m", t0);
    assert_eq!(health.state_name("m", t0), "closed");
    health.record_failure("m", t0);
    assert_eq!(health.state_name("m", t0), "open");
    assert_eq!(health.state_name("m", t0 + Duration::from_secs(29)), "open");
    let half = t0 + COOLDOWN;
    assert_eq!(health.state_name("m", half), "half_open");
    let snap = health.snapshot(t0 + Duration::from_secs(10));
    assert_eq!(snap[0].consecutive_failures, 3);
    assert_eq!(snap[0].cooldown_remaining_secs, 20);
    assert_eq!(snap[0].total_failures, 3);
    health.record_success("m", 12.0, half);
    assert_eq!(health.state_name("m", half), "closed");
    assert_eq!(health.snapshot(half)[0].consecutive_failures, 0);
    assert_eq!(health.ewma_ms("m"), Some(12.0));
}

#[test]
fn half_open_failure_reopens_the_cooldown() {
    let health = TargetHealth::new();
    let t0 = Instant::now();
    for _ in 0..TRIP_FAILURES {
        health.record_failure("m", t0);
    }
    let half = t0 + COOLDOWN;
    assert_eq!(health.state_name("m", half), "half_open");
    health.record_failure("m", half);
    assert_eq!(health.state_name("m", half), "open");
    assert_eq!(health.state_name("m", half + Duration::from_secs(29)), "open");
}

#[test]
fn lowest_latency_orders_unmeasured_then_ewma_and_keeps_open_targets_last() {
    let health = TargetHealth::new();
    let now = Instant::now();
    health.record_success("slow", 80.0, now);
    health.record_success("fast", 10.0, now);
    for _ in 0..TRIP_FAILURES {
        health.record_failure("down", now);
    }
    let ordered = order_targets(
        Some(RouteStrategy::LowestLatency),
        &[
            "slow".into(),
            "down".into(),
            "cold-b".into(),
            "fast".into(),
            "cold-a".into(),
        ],
        &health,
        now,
    );
    assert_eq!(ordered, vec!["cold-b", "cold-a", "fast", "slow", "down"]);

    let failover = order_targets(
        Some(RouteStrategy::Failover),
        &["down".into(), "b".into(), "a".into()],
        &health,
        now,
    );
    assert_eq!(failover, vec!["b", "a", "down"]);

    for _ in 0..TRIP_FAILURES {
        health.record_failure("also", now);
    }
    let all_open = order_targets(
        Some(RouteStrategy::LowestLatency),
        &["down".into(), "also".into()],
        &health,
        now,
    );
    assert_eq!(all_open, vec!["down", "also"]);
}

#[test]
fn half_open_gates_to_one_concurrent_probe_and_caps_cardinality() {
    let h = TargetHealth::new();
    let t0 = Instant::now();
    h.record_success("healthy", 10.0, t0);
    for _ in 0..TRIP_FAILURES {
        h.record_failure("flaky", t0);
        h.record_failure("secondary", t0);
    }
    let half = t0 + COOLDOWN;
    let ids = ["flaky".to_owned(), "secondary".to_owned(), "healthy".to_owned()];
    assert_eq!(
        order_targets(Some(RouteStrategy::Failover), &ids, &h, half),
        vec!["flaky", "secondary", "healthy"]
    );
    assert_eq!(
        order_targets(Some(RouteStrategy::Failover), &ids, &h, half),
        vec!["flaky", "secondary", "healthy"]
    );

    let ProbeClaim::Claimed(guard) = h.try_claim_probe("flaky", half) else {
        panic!("expected first claim on flaky");
    };
    assert!(matches!(h.try_claim_probe("flaky", half), ProbeClaim::Busy));
    assert_eq!(
        order_targets(Some(RouteStrategy::Failover), &ids, &h, half),
        vec!["secondary", "healthy", "flaky"]
    );

    drop(guard);
    let ProbeClaim::Claimed(mut reclaimed) = h.try_claim_probe("flaky", half) else {
        panic!("expected reclaim after drop");
    };
    reclaimed.disarm();
    h.record_failure("flaky", half);
    assert_eq!(h.state_name("flaky", half), "open");

    for i in 0..=(MAX_TRACKED + 10) {
        h.record_success(&format!("m-{i}"), 5.0, t0 + Duration::from_secs(i as u64));
    }
    assert!(h.snapshot(t0).len() <= MAX_TRACKED);
}

#[test]
fn write_prometheus_reports_half_open_only_when_half_open() {
    let health = TargetHealth::new();
    let now = Instant::now();
    health.record_success("closed_t", 10.0, now);
    for _ in 0..TRIP_FAILURES {
        health.record_failure("open_t", now);
    }
    health.trip_half_open_for_test("half_t");

    let mut out = String::new();
    health.write_prometheus(&mut out);

    assert!(out.contains("# TYPE kurokeep_target_circuit_half_open gauge\n"));
    assert!(!out.contains("kurokeep_target_circuit_half_open{resource_id=\"closed_t\"}"));
    assert!(!out.contains("kurokeep_target_circuit_half_open{resource_id=\"open_t\"}"));
    assert!(out.contains("kurokeep_target_circuit_open{resource_id=\"open_t\"} 1\n"));
    assert!(out.contains("kurokeep_target_circuit_open{resource_id=\"half_t\"} 0\n"));
    assert!(out.contains("kurokeep_target_circuit_half_open{resource_id=\"half_t\"} 1\n"));

    health.record_success("half_t", 12.0, Instant::now());
    let mut after = String::new();
    health.write_prometheus(&mut after);
    assert!(!after.contains("kurokeep_target_circuit_half_open{resource_id=\"half_t\"}"));
}

#[test]
fn reset_clears_open_circuit_and_ewma_without_allocating_or_reusing_probe_gen() {
    let health = TargetHealth::new();
    let now = Instant::now();

    health.reset("never-seen");
    assert!(health.snapshot(now).is_empty());

    health.record_success("t1", 50.0, now);
    for _ in 0..TRIP_FAILURES {
        health.record_failure("t1", now);
    }
    assert_eq!(health.state_name("t1", now), "open");
    assert!(health.ewma_ms("t1").is_some());

    health.reset("t1");
    assert_eq!(health.state_name("t1", now), "closed");
    assert!(health.ewma_ms("t1").is_none());
    let t1 = health
        .snapshot(now)
        .into_iter()
        .find(|s| s.resource_id == "t1")
        .expect("t1 tracked");
    assert_eq!(t1.consecutive_failures, 0);
    assert_eq!(t1.total_failures, u64::from(TRIP_FAILURES));
    assert_eq!(t1.total_successes, 1);

    for _ in 0..TRIP_FAILURES {
        health.record_failure("t2", now);
    }
    let half_at = now + COOLDOWN + Duration::from_secs(1);
    let ProbeClaim::Claimed(old_guard) = health.try_claim_probe("t2", half_at) else {
        panic!("expected claimed pre-reset probe");
    };
    health.reset("t2");
    for _ in 0..TRIP_FAILURES {
        health.record_failure("t2", half_at);
    }
    let after_re_trip = half_at + COOLDOWN + Duration::from_secs(1);
    let ProbeClaim::Claimed(new_guard) = health.try_claim_probe("t2", after_re_trip) else {
        panic!("expected claimed post-reset probe");
    };
    drop(old_guard);
    assert!(matches!(
        health.try_claim_probe("t2", after_re_trip),
        ProbeClaim::Busy
    ));
    drop(new_guard);
    assert!(matches!(
        health.try_claim_probe("t2", after_re_trip),
        ProbeClaim::Claimed(_)
    ));
}

#[test]
fn stale_epoch_completions_are_ignored_after_reset() {
    let h = TargetHealth::new();
    let now = Instant::now();

    // Tracked target: stale completions are ignored; fresh-epoch completion records normally.
    h.record_success("t1", 50.0, now);
    let stale = h.begin_attempt("t1");
    h.reset("t1");
    for _ in 0..TRIP_FAILURES {
        assert!(!h.record_failure_for_epoch("t1", &stale, now));
    }
    assert!(!h.record_success_for_epoch("t1", &stale, 99.0, now));
    assert_eq!(h.state_name("t1", now), "closed");
    assert!(h.ewma_ms("t1").is_none());
    let fresh = h.begin_attempt("t1");
    assert!(h.record_success_for_epoch("t1", &fresh, 25.0, now));
    assert_eq!(h.ewma_ms("t1"), Some(25.0));

    // Untracked target: reset without insertion still rejects stale writes without allocating.
    let stale_u = h.begin_attempt("u");
    h.reset("u");
    assert!(h.snapshot(now).iter().all(|s| s.resource_id != "u"));
    assert!(!h.record_failure_for_epoch("u", &stale_u, now));
    assert!(h.snapshot(now).iter().all(|s| s.resource_id != "u"));
    let ok_u = h.begin_attempt("u");
    assert!(h.record_failure_for_epoch("u", &ok_u, now));
    assert_eq!(
        h.snapshot(now)
            .iter()
            .find(|s| s.resource_id == "u")
            .map(|s| s.consecutive_failures),
        Some(1)
    );

    // >4,096 unrelated resets leave tracked and cold targets' active attempts intact without allocation.
    let keep = h.begin_attempt("t1");
    let cold_ep = h.begin_attempt("cold");
    for i in 0..=(MAX_TRACKED + 10) {
        h.reset(&format!("other-{i}"));
    }
    assert!(h.record_success_for_epoch("t1", &keep, 35.0, now));
    assert_eq!(h.ewma_ms("t1"), Some(27.5));
    for _ in 0..TRIP_FAILURES {
        assert!(h.record_failure_for_epoch("cold", &cold_ep, now));
    }
    assert_eq!(h.state_name("cold", now), "open");
    assert!(
        h.snapshot(now)
            .iter()
            .all(|s| !s.resource_id.starts_with("other-"))
    );
}

#[test]
fn stale_probe_guard_cannot_collide_after_target_eviction() {
    let h = TargetHealth::new();
    let t0 = Instant::now();
    for _ in 0..TRIP_FAILURES {
        h.record_failure("evict-probe", t0);
    }
    let half1 = t0 + COOLDOWN + Duration::from_secs(1);
    let ProbeClaim::Claimed(old_guard) = h.try_claim_probe("evict-probe", half1) else {
        panic!("expected first probe claim");
    };

    for i in 0..MAX_TRACKED {
        h.record_success(
            &format!("fill-{i}"),
            5.0,
            half1 + Duration::from_secs(1 + i as u64),
        );
    }
    assert!(h.snapshot(half1).iter().all(|s| s.resource_id != "evict-probe"));

    let t2 = half1 + Duration::from_secs(5_000);
    for _ in 0..TRIP_FAILURES {
        h.record_failure("evict-probe", t2);
    }
    let half2 = t2 + COOLDOWN + Duration::from_secs(1);
    let ProbeClaim::Claimed(new_guard) = h.try_claim_probe("evict-probe", half2) else {
        panic!("expected second probe claim");
    };

    drop(old_guard);
    assert!(matches!(
        h.try_claim_probe("evict-probe", half2),
        ProbeClaim::Busy
    ));
    drop(new_guard);
    assert!(matches!(
        h.try_claim_probe("evict-probe", half2),
        ProbeClaim::Claimed(_)
    ));
}
