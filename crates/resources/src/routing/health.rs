//! In-memory passive circuit breaker and EWMA latency for route targets.
//!
//! Three consecutive upstream failures or timeouts open a target for 30 seconds.
//! After the cooldown the target is half-open until a success closes it. EWMA uses alpha 0.25.

use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::{Value, json};

const TRIP_FAILURES: u32 = 3;
const COOLDOWN: Duration = Duration::from_secs(30);
const EWMA_ALPHA: f64 = 0.25;
const MAX_TRACKED_TARGETS: usize = 4_096;

#[derive(Debug, Clone, Default)]
struct TargetStats {
    consecutive_failures: u32,
    open_until: Option<Instant>,
    probe_until: Option<Instant>,
    probe_gen: u64,
    last_seen: Option<Instant>,
    ewma_ms: Option<f64>,
    total_successes: u64,
    total_failures: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct OrderingSnapshot {
    pub(crate) defer_to_tail: bool,
    pub(crate) ewma_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TargetHealthSummary {
    pub resource_id: String,
    pub state: String,
    pub consecutive_failures: u32,
    pub cooldown_remaining_secs: u64,
    pub ewma_ms: Option<f64>,
    pub total_successes: u64,
    pub total_failures: u64,
}

#[derive(Clone)]
pub struct TargetHealth {
    targets: Arc<Mutex<HashMap<String, TargetStats>>>,
}

impl std::fmt::Debug for TargetHealth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TargetHealth").finish_non_exhaustive()
    }
}

/// Dispatch-scoped ownership of a single half-open probe slot. Dropping without [`Self::disarm`]
/// releases `probe_until` immediately so preflight refusals, cancellations, or non-target 4xx
/// errors never burn the 30-second probe window.
#[derive(Debug)]
pub(crate) struct HalfOpenProbeGuard {
    health: TargetHealth,
    resource_id: String,
    probe_gen: u64,
    disarmed: bool,
}

impl HalfOpenProbeGuard {
    pub(crate) fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for HalfOpenProbeGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let mut map = self.health.lock();
        if let Some(stats) = map.get_mut(&self.resource_id)
            && stats.probe_gen == self.probe_gen
        {
            stats.probe_until = None;
        }
    }
}

#[derive(Debug)]
pub(crate) enum ProbeClaim {
    NotNeeded,
    Claimed(HalfOpenProbeGuard),
    Busy,
}

impl TargetHealth {
    pub fn new() -> Self {
        Self {
            targets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, TargetStats>> {
        self.targets.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn ensure_capacity(map: &mut HashMap<String, TargetStats>, resource_id: &str) {
        if map.len() >= MAX_TRACKED_TARGETS
            && !map.contains_key(resource_id)
            && let Some(oldest) = map
                .iter()
                .min_by(|(a_id, a_stats), (b_id, b_stats)| {
                    a_stats
                        .last_seen
                        .cmp(&b_stats.last_seen)
                        .then_with(|| a_id.cmp(b_id))
                })
                .map(|(id, _)| id.clone())
        {
            map.remove(&oldest);
        }
    }

    pub fn record_success(&self, resource_id: &str, latency_ms: f64, now: Instant) {
        let mut map = self.lock();
        Self::ensure_capacity(&mut map, resource_id);
        let stats = map.entry(resource_id.to_owned()).or_default();
        stats.last_seen = Some(now);
        stats.total_successes = stats.total_successes.saturating_add(1);
        stats.consecutive_failures = 0;
        stats.open_until = None;
        stats.probe_until = None;
        stats.probe_gen = stats.probe_gen.wrapping_add(1);
        if latency_ms.is_finite() && latency_ms >= 0.0 {
            stats.ewma_ms = Some(match stats.ewma_ms {
                Some(prev) => EWMA_ALPHA.mul_add(latency_ms, (1.0 - EWMA_ALPHA) * prev),
                None => latency_ms,
            });
        }
    }

    pub fn record_failure(&self, resource_id: &str, now: Instant) {
        let mut map = self.lock();
        Self::ensure_capacity(&mut map, resource_id);
        let stats = map.entry(resource_id.to_owned()).or_default();
        stats.last_seen = Some(now);
        stats.total_failures = stats.total_failures.saturating_add(1);
        stats.consecutive_failures = stats.consecutive_failures.saturating_add(1);
        stats.probe_until = None;
        stats.probe_gen = stats.probe_gen.wrapping_add(1);
        if stats.consecutive_failures >= TRIP_FAILURES {
            stats.open_until = Some(now.checked_add(COOLDOWN).unwrap_or(now));
        }
    }

    pub(crate) fn snapshot_for_ordering(&self, targets: &[String], now: Instant) -> Vec<OrderingSnapshot> {
        let map = self.lock();
        targets
            .iter()
            .map(|id| match map.get(id) {
                Some(stats) => match stats.open_until {
                    Some(until) if now < until => OrderingSnapshot {
                        defer_to_tail: true,
                        ewma_ms: stats.ewma_ms,
                    },
                    Some(_) => {
                        if stats.probe_until.is_some_and(|p| now < p) {
                            OrderingSnapshot {
                                defer_to_tail: true,
                                ewma_ms: stats.ewma_ms,
                            }
                        } else {
                            OrderingSnapshot {
                                defer_to_tail: false,
                                ewma_ms: None,
                            }
                        }
                    }
                    None => OrderingSnapshot {
                        defer_to_tail: false,
                        ewma_ms: stats.ewma_ms,
                    },
                },
                None => OrderingSnapshot {
                    defer_to_tail: false,
                    ewma_ms: None,
                },
            })
            .collect()
    }

    /// Claim exclusive half-open probe ownership right before dispatching to `resource_id`.
    pub(crate) fn try_claim_probe(&self, resource_id: &str, now: Instant) -> ProbeClaim {
        let mut map = self.lock();
        let Some(stats) = map.get_mut(resource_id) else {
            return ProbeClaim::NotNeeded;
        };
        let Some(until) = stats.open_until else {
            return ProbeClaim::NotNeeded;
        };
        if now < until {
            return ProbeClaim::NotNeeded;
        }
        if stats.probe_until.is_some_and(|p| now < p) {
            return ProbeClaim::Busy;
        }
        stats.probe_gen = stats.probe_gen.wrapping_add(1);
        stats.probe_until = Some(now.checked_add(COOLDOWN).unwrap_or(now));
        ProbeClaim::Claimed(HalfOpenProbeGuard {
            health: self.clone(),
            resource_id: resource_id.to_owned(),
            probe_gen: stats.probe_gen,
            disarmed: false,
        })
    }

    #[cfg(test)]
    pub fn ewma_ms(&self, resource_id: &str) -> Option<f64> {
        self.lock().get(resource_id).and_then(|s| s.ewma_ms)
    }

    #[cfg(test)]
    pub fn state_name(&self, resource_id: &str, now: Instant) -> &'static str {
        let map = self.lock();
        match map.get(resource_id).and_then(|s| s.open_until) {
            Some(until) if now < until => "open",
            Some(_) => "half_open",
            None => "closed",
        }
    }

    pub fn snapshot(&self, now: Instant) -> Vec<TargetHealthSummary> {
        let map = self.lock();
        let mut ids: Vec<&String> = map.keys().collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|id| self.summary_locked(&map, id, now))
            .collect()
    }

    fn summary_locked(
        &self,
        map: &HashMap<String, TargetStats>,
        resource_id: &str,
        now: Instant,
    ) -> Option<TargetHealthSummary> {
        let stats = map.get(resource_id)?;
        let state = match stats.open_until {
            Some(until) if now < until => "open",
            Some(_) => "half_open",
            None => "closed",
        };
        Some(TargetHealthSummary {
            resource_id: resource_id.to_owned(),
            state: state.to_owned(),
            consecutive_failures: stats.consecutive_failures,
            cooldown_remaining_secs: cooldown_remaining(stats.open_until, now),
            ewma_ms: stats.ewma_ms,
            total_successes: stats.total_successes,
            total_failures: stats.total_failures,
        })
    }

    pub fn summary_value(&self, resource_id: &str, now: Instant) -> Value {
        let map = self.lock();
        if let Some(summary) = self.summary_locked(&map, resource_id, now) {
            return json_summary(&summary);
        }
        json!({
            "state": "closed",
            "consecutive_failures": 0,
            "cooldown_remaining_secs": 0,
            "ewma_ms": null,
            "total_successes": 0,
            "total_failures": 0,
        })
    }

    #[doc(hidden)]
    pub fn trip_half_open_for_test(&self, resource_id: &str) {
        let past = Instant::now()
            .checked_sub(COOLDOWN + Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        for _ in 0..TRIP_FAILURES {
            self.record_failure(resource_id, past);
        }
    }

    pub fn write_prometheus(&self, out: &mut String) {
        let now = Instant::now();
        let snap = self.snapshot(now);
        crate::metrics::write_header(
            out,
            "kurokeep_target_circuit_open",
            "gauge",
            "1 when the target circuit is open, otherwise 0.",
        );
        for row in &snap {
            let id = crate::metrics::escape_label(&row.resource_id);
            let open = u8::from(row.state == "open");
            let _ = writeln!(out, "kurokeep_target_circuit_open{{resource_id=\"{id}\"}} {open}");
        }
        crate::metrics::write_header(
            out,
            "kurokeep_target_ewma_ms",
            "gauge",
            "Exponentially weighted moving average of upstream latency in milliseconds.",
        );
        for row in &snap {
            if let Some(ewma) = row.ewma_ms {
                let id = crate::metrics::escape_label(&row.resource_id);
                let _ = writeln!(out, "kurokeep_target_ewma_ms{{resource_id=\"{id}\"}} {ewma:.6}");
            }
        }
    }
}

impl Default for TargetHealth {
    fn default() -> Self {
        Self::new()
    }
}

pub fn enrich_route_items(health: &TargetHealth, items: &mut [Value]) {
    let now = Instant::now();
    for item in items {
        let Some(targets) = item.get_mut("targets").and_then(Value::as_array_mut) else {
            continue;
        };
        for target in targets {
            let Some(id) = target
                .get("resource_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            if let Some(obj) = target.as_object_mut() {
                obj.insert("target_health".to_owned(), health.summary_value(&id, now));
            }
        }
    }
}

fn cooldown_remaining(open_until: Option<Instant>, now: Instant) -> u64 {
    let Some(until) = open_until else {
        return 0;
    };
    let Some(left) = until.checked_duration_since(now) else {
        return 0;
    };
    let secs = left.as_secs();
    if left.subsec_nanos() == 0 {
        secs
    } else {
        secs.saturating_add(1)
    }
}

fn json_summary(summary: &TargetHealthSummary) -> Value {
    json!({
        "state": summary.state,
        "consecutive_failures": summary.consecutive_failures,
        "cooldown_remaining_secs": summary.cooldown_remaining_secs,
        "ewma_ms": summary.ewma_ms,
        "total_successes": summary.total_successes,
        "total_failures": summary.total_failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::{RouteStrategy, runtime::order_targets};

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
        let half = t0 + Duration::from_secs(30);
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
        for _ in 0..3 {
            health.record_failure("m", t0);
        }
        let half = t0 + Duration::from_secs(30);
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
        for _ in 0..3 {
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

        for _ in 0..3 {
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
        let health = TargetHealth::new();
        let t0 = Instant::now();
        health.record_success("healthy", 10.0, t0);
        for _ in 0..3 {
            health.record_failure("flaky", t0);
            health.record_failure("secondary", t0);
        }
        let half = t0 + Duration::from_secs(30);

        // Read-only ordering must not burn probe windows for flaky or unprobed secondary targets.
        let ordered = order_targets(
            Some(RouteStrategy::Failover),
            &["flaky".into(), "secondary".into(), "healthy".into()],
            &health,
            half,
        );
        assert_eq!(ordered, vec!["flaky", "secondary", "healthy"]);
        let ordered_again = order_targets(
            Some(RouteStrategy::Failover),
            &["flaky".into(), "secondary".into(), "healthy".into()],
            &health,
            half,
        );
        assert_eq!(ordered_again, vec!["flaky", "secondary", "healthy"]);

        let guard = match health.try_claim_probe("flaky", half) {
            ProbeClaim::Claimed(g) => g,
            other => panic!("expected first claim on flaky, got {other:?}"),
        };
        assert!(matches!(health.try_claim_probe("flaky", half), ProbeClaim::Busy));
        // Secondary remained unclaimed during flaky's probe claim.
        let secondary_ordered = order_targets(
            Some(RouteStrategy::Failover),
            &["flaky".into(), "secondary".into(), "healthy".into()],
            &health,
            half,
        );
        assert_eq!(secondary_ordered, vec!["secondary", "healthy", "flaky"]);

        // Dropping an un-disarmed guard releases probe_until immediately (e.g., preflight/cancel).
        drop(guard);
        let mut reclaimed = match health.try_claim_probe("flaky", half) {
            ProbeClaim::Claimed(g) => g,
            other => panic!("expected reclaim after drop, got {other:?}"),
        };
        reclaimed.disarm();
        health.record_failure("flaky", half);
        assert_eq!(health.state_name("flaky", half), "open");

        for i in 0..=(MAX_TRACKED_TARGETS + 10) {
            health.record_success(&format!("m-{i}"), 5.0, t0 + Duration::from_secs(i as u64));
        }
        assert!(health.snapshot(t0).len() <= MAX_TRACKED_TARGETS);
    }
}
