//! Process-lifetime monotonic Prometheus counters held per server instance (`state::Shared`).
//! Zero process-global mutable state; every family caps distinct label tuples at `MAX_SERIES`
//! and collapses any overflow into an `"_other"` bucket.

use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
};

use crate::ledger::SettledRow;

pub(crate) const MAX_SERIES: usize = 4_096;
pub(crate) const OTHER: &str = "_other";

/// Snapshot of process-lifetime counters ordered deterministically by label tuple.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub requests: BTreeMap<(String, String, String, String), u64>,
    pub tokens: BTreeMap<(String, String, &'static str), u64>,
    pub cost_micros: BTreeMap<(String, String), u64>,
    pub guardrail_events: BTreeMap<(String, String, String), u64>,
}

/// Bounded in-memory monotonic counters owned by [`crate::state::Shared`].
#[derive(Default)]
pub struct ProcessMetrics {
    inner: Mutex<MetricsSnapshot>,
    pub(crate) retained: crate::metrics::SnapshotCache,
}

fn bump<K: Ord>(map: &mut BTreeMap<K, u64>, key: K, overflow: K, delta: u64) {
    if let Some(val) = map.get_mut(&key) {
        *val = val.saturating_add(delta);
    } else if map.len() >= MAX_SERIES {
        let val = map.entry(overflow).or_insert(0);
        *val = val.saturating_add(delta);
    } else {
        map.insert(key, delta);
    }
}

impl ProcessMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, MetricsSnapshot> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Increment `kurokeep_requests_total` when a request enters a terminal outcome.
    pub fn record_request(&self, app_id: &str, resource_id: &str, operation: &str, outcome: &str) {
        let mut g = self.lock();
        let key = (
            app_id.into(),
            resource_id.into(),
            operation.into(),
            outcome.into(),
        );
        let overflow = (OTHER.into(), OTHER.into(), OTHER.into(), OTHER.into());
        bump(&mut g.requests, key, overflow, 1);
    }

    /// Increment `kurokeep_tokens_total` and `kurokeep_cost_micros_total` after settlement commits.
    pub fn record_settled(&self, row: &SettledRow) {
        let input = u64::try_from(row.input_tokens).unwrap_or(0);
        let output = u64::try_from(row.output_tokens).unwrap_or(0);
        let cost = u64::try_from(row.cost_micros).unwrap_or(0);
        let mut g = self.lock();
        let tok_other = (OTHER.into(), OTHER.into(), OTHER);
        bump(
            &mut g.tokens,
            (row.app_id.clone(), row.resource_id.clone(), "input"),
            tok_other.clone(),
            input,
        );
        bump(
            &mut g.tokens,
            (row.app_id.clone(), row.resource_id.clone(), "output"),
            tok_other,
            output,
        );
        bump(
            &mut g.cost_micros,
            (row.app_id.clone(), row.resource_id.clone()),
            (OTHER.into(), OTHER.into()),
            cost,
        );
    }

    /// Increment `kurokeep_guardrail_events_total` once per committed `guardrail_hits` row.
    pub fn record_guardrail_event(&self, policy_id: &str, stage: &str, action: &str) {
        let mut g = self.lock();
        let key = (policy_id.into(), stage.into(), action.into());
        let overflow = (OTHER.into(), OTHER.into(), OTHER.into());
        bump(&mut g.guardrail_events, key, overflow, 1);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        self.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req_k(app: &str) -> (String, String, String, String) {
        (app.into(), "res".into(), "model.generate".into(), "ok".into())
    }

    #[test]
    fn monotonic_increments_and_instance_isolation() {
        let (m1, m2) = (ProcessMetrics::new(), ProcessMetrics::new());
        m1.record_request("app-a", "res", "model.generate", "ok");
        m1.record_request("app-a", "res", "model.generate", "ok");
        m1.record_settled(&SettledRow {
            app_id: "app-a".into(),
            resource_id: "res".into(),
            input_tokens: 12,
            output_tokens: 8,
            cost_micros: 45,
        });
        m1.record_settled(&SettledRow {
            app_id: "app-a".into(),
            resource_id: "res".into(),
            input_tokens: -3,
            output_tokens: 4,
            cost_micros: 15,
        });
        m1.record_guardrail_event("pol-1", "input", "redact");
        m1.record_guardrail_event("pol-1", "input", "redact");

        let s1 = m1.snapshot();
        assert_eq!(s1.requests.get(&req_k("app-a")), Some(&2));
        assert_eq!(s1.tokens.get(&("app-a".into(), "res".into(), "input")), Some(&12));
        assert_eq!(
            s1.tokens.get(&("app-a".into(), "res".into(), "output")),
            Some(&12)
        );
        assert_eq!(s1.cost_micros.get(&("app-a".into(), "res".into())), Some(&60));
        assert_eq!(
            s1.guardrail_events
                .get(&("pol-1".into(), "input".into(), "redact".into())),
            Some(&2)
        );
        assert_eq!(m2.snapshot(), MetricsSnapshot::default());
    }

    #[test]
    fn bounded_cardinality_collapses_overflow_into_other_bucket() {
        let m = ProcessMetrics::new();
        for i in 0..(MAX_SERIES + 50) {
            let app = format!("app-{i:04}");
            m.record_request(&app, "res", "model.generate", "ok");
            m.record_guardrail_event(&app, "input", "audit");
            m.record_settled(&SettledRow {
                app_id: app,
                resource_id: "res".into(),
                input_tokens: 1,
                output_tokens: 2,
                cost_micros: 3,
            });
        }
        m.record_request("app-0000", "res", "model.generate", "ok");

        let snap = m.snapshot();
        assert_eq!(snap.requests.len(), MAX_SERIES + 1);
        assert_eq!(snap.cost_micros.len(), MAX_SERIES + 1);
        assert_eq!(snap.guardrail_events.len(), MAX_SERIES + 1);
        assert_eq!(snap.tokens.len(), MAX_SERIES + 1);
        assert_eq!(snap.requests.get(&req_k("app-0000")), Some(&2));
        assert_eq!(
            snap.requests
                .get(&(OTHER.into(), OTHER.into(), OTHER.into(), OTHER.into())),
            Some(&50)
        );
        assert_eq!(snap.cost_micros.get(&(OTHER.into(), OTHER.into())), Some(&150));
        assert_eq!(
            snap.guardrail_events
                .get(&(OTHER.into(), OTHER.into(), OTHER.into())),
            Some(&50)
        );
        assert!(snap.tokens.contains_key(&(OTHER.into(), OTHER.into(), OTHER)));
    }
}
