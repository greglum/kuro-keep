use std::{
    collections::{BTreeMap, HashSet},
    time::{Duration, Instant},
};

use super::{
    RouteStrategy,
    health::{HalfOpenProbeGuard, ProbeClaim, TargetHealth, TargetHealthSummary},
    runtime::order_targets,
};

const COOLDOWN: Duration = Duration::from_secs(30);
const TRIP_FAILURES: u32 = 3;
const EWMA_ALPHA: f64 = 0.25;
const MAX_TRACKED: usize = 4_096;

#[derive(Debug, Clone, Default)]
struct RefTarget {
    consecutive_failures: u32,
    open_until: Option<Instant>,
    probe_until: Option<Instant>,
    probe_gen: u64,
    ewma_ms: Option<f64>,
    total_successes: u64,
    total_failures: u64,
}

impl RefTarget {
    fn state(&self, now: Instant) -> &'static str {
        match self.open_until {
            Some(until) if now < until => "open",
            Some(_) => "half_open",
            None => "closed",
        }
    }

    fn cooldown_remaining_secs(&self, now: Instant) -> u64 {
        let Some(until) = self.open_until else {
            return 0;
        };
        let Some(left) = until.checked_duration_since(now) else {
            return 0;
        };
        let secs = left.as_secs();
        if left.subsec_nanos() == 0 { secs } else { secs + 1 }
    }

    fn summary(&self, resource_id: &str, now: Instant) -> TargetHealthSummary {
        TargetHealthSummary {
            resource_id: resource_id.to_owned(),
            state: self.state(now).to_owned(),
            consecutive_failures: self.consecutive_failures,
            cooldown_remaining_secs: self.cooldown_remaining_secs(now),
            ewma_ms: self.ewma_ms,
            total_successes: self.total_successes,
            total_failures: self.total_failures,
        }
    }
}

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[test]
fn state_machine_and_ordering_match_reference_model() {
    let ids = ["alpha", "beta", "gamma", "delta", "epsilon"];
    let health = TargetHealth::new();
    let mut model: BTreeMap<String, RefTarget> = BTreeMap::new();
    let mut active_guards: Vec<(String, u64, HalfOpenProbeGuard)> = Vec::new();
    let mut rng = XorShift64(0x9e37_79b9_7f4a_7c15);
    let mut now = Instant::now();

    let latency_samples = [
        0.0_f64,
        12.5,
        85.0,
        240.25,
        -1.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    let advances = [
        Duration::ZERO,
        Duration::from_millis(1),
        Duration::from_millis(999),
        Duration::from_secs(10),
        Duration::from_secs(29),
        Duration::from_secs(30),
    ];

    for step in 0..600 {
        let r = rng.next();
        let target_id = ids[(r as usize) % ids.len()].to_owned();
        match (r >> 4) % 7 {
            0 | 1 => {
                let lat = latency_samples[((r >> 8) as usize) % latency_samples.len()];
                health.record_success(&target_id, lat, now);
                let entry = model.entry(target_id).or_default();
                entry.total_successes += 1;
                entry.consecutive_failures = 0;
                entry.open_until = None;
                entry.probe_until = None;
                entry.probe_gen = entry.probe_gen.wrapping_add(1);
                if lat.is_finite() && lat >= 0.0 {
                    entry.ewma_ms = Some(match entry.ewma_ms {
                        Some(prev) => EWMA_ALPHA.mul_add(lat, (1.0 - EWMA_ALPHA) * prev),
                        None => lat,
                    });
                }
            }
            2 => {
                health.record_failure(&target_id, now);
                let entry = model.entry(target_id).or_default();
                entry.total_failures += 1;
                entry.consecutive_failures += 1;
                entry.probe_until = None;
                entry.probe_gen = entry.probe_gen.wrapping_add(1);
                if entry.consecutive_failures >= TRIP_FAILURES {
                    entry.open_until = Some(now + COOLDOWN);
                }
            }
            3 => {
                now += advances[((r >> 8) as usize) % advances.len()];
            }
            4 => {
                let claim = health.try_claim_probe(&target_id, now);
                let model_res = model.get_mut(&target_id).and_then(|st| {
                    let until = st.open_until?;
                    if now < until {
                        return None;
                    }
                    if st.probe_until.is_some_and(|p| now < p) {
                        return Some(None);
                    }
                    st.probe_gen = st.probe_gen.wrapping_add(1);
                    st.probe_until = Some(now + COOLDOWN);
                    Some(Some(st.probe_gen))
                });
                match (claim, model_res) {
                    (ProbeClaim::NotNeeded, None) => {}
                    (ProbeClaim::Busy, Some(None)) => {}
                    (ProbeClaim::Claimed(g), Some(Some(claimed_gen))) => {
                        active_guards.push((target_id, claimed_gen, g));
                    }
                    (got, expected) => panic!("step {step}: claim {got:?} vs {expected:?}"),
                }
            }
            5 => {
                if !active_guards.is_empty() {
                    let idx = ((r >> 8) as usize) % active_guards.len();
                    let (id, probe_gen, mut guard) = active_guards.swap_remove(idx);
                    if (r >> 12).is_multiple_of(2) {
                        guard.disarm();
                    } else if let Some(st) = model.get_mut(&id)
                        && st.probe_gen == probe_gen
                    {
                        st.probe_until = None;
                    }
                    drop(guard);
                }
            }
            _ => {
                let start = ((r >> 8) as usize) % ids.len();
                let mut subset: Vec<String> = ids[start..]
                    .iter()
                    .chain(ids[..start].iter())
                    .take(1 + ((r >> 12) as usize) % ids.len())
                    .map(|s| (*s).to_owned())
                    .collect();
                if step % 17 == 0 && subset.len() > 1 {
                    subset.reverse();
                }

                let mut pre_deferred = Vec::with_capacity(subset.len());
                let mut pre_ewma = Vec::with_capacity(subset.len());
                for id in &subset {
                    let Some(st) = model.get(id) else {
                        pre_deferred.push(false);
                        pre_ewma.push(None);
                        continue;
                    };
                    match st.open_until {
                        Some(until) if now < until => {
                            pre_deferred.push(true);
                            pre_ewma.push(st.ewma_ms);
                        }
                        Some(_) if st.probe_until.is_some_and(|p| now < p) => {
                            pre_deferred.push(true);
                            pre_ewma.push(st.ewma_ms);
                        }
                        Some(_) => {
                            pre_deferred.push(false);
                            pre_ewma.push(None);
                        }
                        None => {
                            pre_deferred.push(false);
                            pre_ewma.push(st.ewma_ms);
                        }
                    }
                }

                let strategy = match (r >> 16) % 4 {
                    0 => Some(RouteStrategy::Failover),
                    1 => Some(RouteStrategy::Weighted),
                    2 => Some(RouteStrategy::LowestLatency),
                    _ => None,
                };
                let ordered = order_targets(strategy, &subset, &health, now);

                let expected_set: HashSet<&String> = subset.iter().collect();
                let got_set: HashSet<&String> = ordered.iter().collect();
                assert_eq!(ordered.len(), subset.len(), "step {step}: length mismatch");
                assert_eq!(got_set, expected_set, "step {step}: permutation mismatch");

                let meta: BTreeMap<&str, (bool, Option<f64>)> = subset
                    .iter()
                    .enumerate()
                    .map(|(i, id)| (id.as_str(), (pre_deferred[i], pre_ewma[i])))
                    .collect();

                let mut seen_deferred = false;
                let mut front_measured_ewma: Option<f64> = None;
                let mut seen_measured = false;
                for id in &ordered {
                    let (deferred, ewma) = meta[id.as_str()];
                    if deferred {
                        seen_deferred = true;
                    } else {
                        assert!(
                            !seen_deferred,
                            "step {step}: non-deferred target {id} appeared after deferred target in {ordered:?}"
                        );
                        if strategy == Some(RouteStrategy::LowestLatency) {
                            match ewma {
                                None => assert!(
                                    !seen_measured,
                                    "step {step}: unmeasured target {id} appeared after measured target in {ordered:?}"
                                ),
                                Some(ms) => {
                                    seen_measured = true;
                                    if let Some(prev) = front_measured_ewma {
                                        assert!(
                                            ms >= prev,
                                            "step {step}: ewma inverted ({prev} then {ms}) in {ordered:?}"
                                        );
                                    }
                                    front_measured_ewma = Some(ms);
                                }
                            }
                        }
                    }
                }
            }
        }

        let got = health.snapshot(now);
        let want: Vec<TargetHealthSummary> = model.iter().map(|(id, st)| st.summary(id, now)).collect();
        assert_eq!(got.len(), want.len(), "step {step}: snapshot len mismatch");
        for (g, w) in got.iter().zip(want.iter()) {
            assert_eq!(g.resource_id, w.resource_id);
            assert_eq!(g.state, w.state, "step {step}: state for {}", g.resource_id);
            assert_eq!(g.consecutive_failures, w.consecutive_failures);
            assert_eq!(
                g.cooldown_remaining_secs, w.cooldown_remaining_secs,
                "step {step}: cooldown_remaining for {}",
                g.resource_id
            );
            assert_eq!(g.total_successes, w.total_successes);
            assert_eq!(g.total_failures, w.total_failures);
            match (g.ewma_ms, w.ewma_ms) {
                (Some(ga), Some(wa)) => {
                    assert!(ga.is_finite() && ga >= 0.0);
                    assert!((ga - wa).abs() < 1e-12, "step {step}: ewma {ga} != {wa}");
                }
                (None, None) => {}
                (ga, wa) => panic!("step {step}: ewma presence mismatch {ga:?} vs {wa:?}"),
            }
        }
    }
}

#[test]
fn lru_eviction_breaks_timestamp_ties_lexicographically_and_refreshes_on_touch() {
    let health = TargetHealth::new();
    let t0 = Instant::now();
    health.record_success("tie-b", 10.0, t0);
    health.record_success("tie-a", 10.0, t0);
    for i in 2..MAX_TRACKED {
        health.record_success(&format!("z-{i:04}"), 10.0, t0 + Duration::from_millis(i as u64));
    }
    assert_eq!(health.snapshot(t0).len(), MAX_TRACKED);

    // Refresh "tie-a" so "tie-b" becomes the strictly oldest tracked target.
    health.record_failure("tie-a", t0 + Duration::from_secs(60));
    health.record_success("overflow-1", 5.0, t0 + Duration::from_secs(61));

    let snap = health.snapshot(t0 + Duration::from_secs(61));
    assert_eq!(snap.len(), MAX_TRACKED);
    assert!(snap.iter().any(|s| s.resource_id == "tie-a"));
    assert!(!snap.iter().any(|s| s.resource_id == "tie-b"));
    assert!(snap.iter().any(|s| s.resource_id == "overflow-1"));

    // On equal oldest timestamps, lexicographically smaller id is evicted first.
    let tied_health = TargetHealth::new();
    tied_health.record_success("same-b", 10.0, t0);
    tied_health.record_success("same-a", 10.0, t0);
    for i in 2..MAX_TRACKED {
        tied_health.record_success(&format!("z-{i:04}"), 10.0, t0 + Duration::from_millis(i as u64));
    }
    tied_health.record_success("overflow-2", 5.0, t0 + Duration::from_secs(61));
    let tied_snap = tied_health.snapshot(t0 + Duration::from_secs(61));
    assert!(!tied_snap.iter().any(|s| s.resource_id == "same-a"));
    assert!(tied_snap.iter().any(|s| s.resource_id == "same-b"));
}

#[test]
fn write_prometheus_escapes_labels_and_reports_ewma() {
    let health = TargetHealth::new();
    let now = Instant::now();
    let id = "a\\b\"c\nd";
    health.record_success(id, 42.5, now);

    let mut out = String::new();
    health.write_prometheus(&mut out);

    assert!(out.contains("kurokeep_target_circuit_open{resource_id=\"a\\\\b\\\"c\\nd\"} 0\n"));
    assert!(out.contains("kurokeep_target_ewma_ms{resource_id=\"a\\\\b\\\"c\\nd\"} 42.500000\n"));
}
