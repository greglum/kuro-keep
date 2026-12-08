//! In-memory passive circuit breaker and EWMA latency for route targets.
//!
//! Three consecutive upstream failures or timeouts open a target for 30 seconds.
//! After the cooldown the target is half-open until a success closes it. EWMA uses alpha 0.25.

use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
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

#[derive(Default)]
struct HealthState {
    targets: HashMap<String, TargetStats>,
    active_epochs: HashMap<String, Weak<AtomicBool>>,
    next_probe_gen: u64,
}

impl HealthState {
    fn alloc_probe_gen(next: &mut u64) -> u64 {
        *next = next.wrapping_add(1);
        if *next == 0 {
            *next = 1;
        }
        *next
    }
}

/// In-flight attempt epoch for one resource. Invalidated in place if that resource's health is
/// reset while the attempt is running, and removed from `active_epochs` when the last owner drops.
#[derive(Debug)]
pub struct HealthEpoch {
    health: TargetHealth,
    resource_id: String,
    flag: Option<Arc<AtomicBool>>,
}

impl HealthEpoch {
    fn is_valid_for(&self, resource_id: &str) -> bool {
        self.resource_id == resource_id && self.flag.as_ref().is_some_and(|f| f.load(Ordering::Acquire))
    }
}

impl Drop for HealthEpoch {
    fn drop(&mut self) {
        let Some(flag) = self.flag.take() else {
            return;
        };
        let weak = Arc::downgrade(&flag);
        if Arc::into_inner(flag).is_some() {
            let mut guard = self.health.lock();
            if guard
                .active_epochs
                .get(&self.resource_id)
                .is_some_and(|cur| cur.ptr_eq(&weak))
            {
                guard.active_epochs.remove(&self.resource_id);
            }
        }
    }
}

#[derive(Clone)]
pub struct TargetHealth {
    state: Arc<Mutex<HealthState>>,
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
        let mut guard = self.health.lock();
        if let Some(stats) = guard.targets.get_mut(&self.resource_id)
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
            state: Arc::new(Mutex::new(HealthState::default())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HealthState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Capture an in-flight epoch token for `resource_id` before routing an attempt.
    pub fn begin_attempt(&self, resource_id: &str) -> HealthEpoch {
        let mut guard = self.lock();
        let flag = if let Some(existing) = guard
            .active_epochs
            .get(resource_id)
            .and_then(Weak::upgrade)
            .filter(|f| f.load(Ordering::Acquire))
        {
            existing
        } else {
            let fresh = Arc::new(AtomicBool::new(true));
            guard
                .active_epochs
                .insert(resource_id.to_owned(), Arc::downgrade(&fresh));
            fresh
        };
        HealthEpoch {
            health: self.clone(),
            resource_id: resource_id.to_owned(),
            flag: Some(flag),
        }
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

    #[cfg(test)]
    pub fn record_success(&self, resource_id: &str, latency_ms: f64, now: Instant) {
        self.record_success_inner(resource_id, None, latency_ms, now);
    }

    /// Record a successful response only if `epoch` is still valid for `resource_id`.
    pub fn record_success_for_epoch(
        &self,
        resource_id: &str,
        epoch: &HealthEpoch,
        latency_ms: f64,
        now: Instant,
    ) -> bool {
        self.record_success_inner(resource_id, Some(epoch), latency_ms, now)
    }

    fn record_success_inner(
        &self,
        resource_id: &str,
        expected_epoch: Option<&HealthEpoch>,
        latency_ms: f64,
        now: Instant,
    ) -> bool {
        let mut guard = self.lock();
        if let Some(ep) = expected_epoch
            && !ep.is_valid_for(resource_id)
        {
            return false;
        }
        Self::ensure_capacity(&mut guard.targets, resource_id);
        let stats = guard.targets.entry(resource_id.to_owned()).or_default();
        stats.last_seen = Some(now);
        stats.total_successes = stats.total_successes.saturating_add(1);
        stats.consecutive_failures = 0;
        stats.open_until = None;
        stats.probe_until = None;
        stats.probe_gen = 0;
        if latency_ms.is_finite() && latency_ms >= 0.0 {
            stats.ewma_ms = Some(match stats.ewma_ms {
                Some(prev) => EWMA_ALPHA.mul_add(latency_ms, (1.0 - EWMA_ALPHA) * prev),
                None => latency_ms,
            });
        }
        true
    }

    pub fn record_failure(&self, resource_id: &str, now: Instant) {
        self.record_failure_inner(resource_id, None, now);
    }

    /// Record an upstream failure only if `epoch` is still valid for `resource_id`.
    pub fn record_failure_for_epoch(&self, resource_id: &str, epoch: &HealthEpoch, now: Instant) -> bool {
        self.record_failure_inner(resource_id, Some(epoch), now)
    }

    fn record_failure_inner(
        &self,
        resource_id: &str,
        expected_epoch: Option<&HealthEpoch>,
        now: Instant,
    ) -> bool {
        let mut guard = self.lock();
        if let Some(ep) = expected_epoch
            && !ep.is_valid_for(resource_id)
        {
            return false;
        }
        Self::ensure_capacity(&mut guard.targets, resource_id);
        let stats = guard.targets.entry(resource_id.to_owned()).or_default();
        stats.last_seen = Some(now);
        stats.total_failures = stats.total_failures.saturating_add(1);
        stats.consecutive_failures = stats.consecutive_failures.saturating_add(1);
        stats.probe_until = None;
        stats.probe_gen = 0;
        if stats.consecutive_failures >= TRIP_FAILURES {
            stats.open_until = Some(now.checked_add(COOLDOWN).unwrap_or(now));
        }
        true
    }

    pub(crate) fn snapshot_for_ordering(&self, targets: &[String], now: Instant) -> Vec<OrderingSnapshot> {
        let guard = self.lock();
        let map = &guard.targets;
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
        let mut guard = self.lock();
        let HealthState {
            targets,
            next_probe_gen,
            ..
        } = &mut *guard;
        let Some(stats) = targets.get_mut(resource_id) else {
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
        stats.probe_gen = HealthState::alloc_probe_gen(next_probe_gen);
        stats.probe_until = Some(now.checked_add(COOLDOWN).unwrap_or(now));
        ProbeClaim::Claimed(HalfOpenProbeGuard {
            health: self.clone(),
            resource_id: resource_id.to_owned(),
            probe_gen: stats.probe_gen,
            disarmed: false,
        })
    }

    /// Invalidate active in-flight attempt epochs for `resource_id` and clear any tracked
    /// circuit/latency state without inserting a health entry into `targets`.
    pub fn reset(&self, resource_id: &str) {
        let mut guard = self.lock();
        if let Some(weak) = guard.active_epochs.remove(resource_id)
            && let Some(flag) = weak.upgrade()
        {
            flag.store(false, Ordering::Release);
        }
        let Some(stats) = guard.targets.get_mut(resource_id) else {
            return;
        };
        stats.consecutive_failures = 0;
        stats.open_until = None;
        stats.probe_until = None;
        stats.probe_gen = 0;
        stats.ewma_ms = None;
    }

    #[cfg(test)]
    pub fn ewma_ms(&self, resource_id: &str) -> Option<f64> {
        self.lock().targets.get(resource_id).and_then(|s| s.ewma_ms)
    }

    #[cfg(test)]
    pub fn state_name(&self, resource_id: &str, now: Instant) -> &'static str {
        let guard = self.lock();
        match guard.targets.get(resource_id).and_then(|s| s.open_until) {
            Some(until) if now < until => "open",
            Some(_) => "half_open",
            None => "closed",
        }
    }

    pub fn snapshot(&self, now: Instant) -> Vec<TargetHealthSummary> {
        let guard = self.lock();
        let mut ids: Vec<&String> = guard.targets.keys().collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|id| self.summary_locked(&guard.targets, id, now))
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
        let guard = self.lock();
        if let Some(summary) = self.summary_locked(&guard.targets, resource_id, now) {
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
            "kurokeep_target_circuit_half_open",
            "gauge",
            "1 when the target circuit is half_open.",
        );
        for row in &snap {
            if row.state == "half_open" {
                let id = crate::metrics::escape_label(&row.resource_id);
                let _ = writeln!(out, "kurokeep_target_circuit_half_open{{resource_id=\"{id}\"}} 1");
            }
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
