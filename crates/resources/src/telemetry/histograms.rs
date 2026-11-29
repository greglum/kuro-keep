//! Bounded cumulative OTel GenAI histograms and monotonic cost counters per server instance.

use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
};

pub(crate) const MAX_SERIES: usize = 2_048;
const OTHER: &str = "_other";

/// OTel GenAI semantic convention bucket boundaries for `gen_ai.client.token.usage`.
pub const TOKEN_USAGE_BOUNDS: &[f64] = &[
    1.0, 4.0, 16.0, 64.0, 256.0, 1024.0, 4096.0, 16384.0, 65536.0, 262144.0, 1048576.0, 4194304.0,
    16777216.0, 67108864.0,
];

/// OTel GenAI semantic convention bucket boundaries (seconds) for `gen_ai.client.operation.duration`.
pub const DURATION_BOUNDS: &[f64] = &[
    0.01, 0.02, 0.04, 0.08, 0.16, 0.32, 0.64, 1.28, 2.56, 5.12, 10.24, 20.48, 40.96, 81.92,
];

/// OTel GenAI semantic convention bucket boundaries (seconds) for `gen_ai.server.time_to_first_token`.
pub const TTFT_BOUNDS: &[f64] = &[
    0.001, 0.005, 0.01, 0.02, 0.04, 0.06, 0.08, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

#[derive(Debug, Clone, PartialEq)]
pub struct ExplicitHistogram {
    pub bounds: &'static [f64],
    pub counts: Vec<u64>,
    pub sum: f64,
    pub total_count: u64,
}

impl ExplicitHistogram {
    pub fn new(bounds: &'static [f64]) -> Self {
        Self {
            bounds,
            counts: vec![0; bounds.len() + 1],
            sum: 0.0,
            total_count: 0,
        }
    }

    pub fn observe(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        let v = value.max(0.0);
        let idx = self
            .bounds
            .iter()
            .position(|&b| v <= b)
            .unwrap_or(self.bounds.len());
        self.counts[idx] = self.counts[idx].saturating_add(1);
        self.total_count = self.total_count.saturating_add(1);
        self.sum += v;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TokenKey {
    pub operation: String,
    pub provider: String,
    pub token_type: String,
    pub model: String,
    pub app_id: String,
    pub resource_id: String,
}

impl TokenKey {
    fn other() -> Self {
        Self {
            operation: OTHER.into(),
            provider: OTHER.into(),
            token_type: OTHER.into(),
            model: OTHER.into(),
            app_id: OTHER.into(),
            resource_id: OTHER.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DurationKey {
    pub operation: String,
    pub provider: String,
    pub model: String,
    pub app_id: String,
    pub resource_id: String,
    pub error_type: String,
}

impl DurationKey {
    fn other() -> Self {
        Self {
            operation: OTHER.into(),
            provider: OTHER.into(),
            model: OTHER.into(),
            app_id: OTHER.into(),
            resource_id: OTHER.into(),
            error_type: OTHER.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TtftKey {
    pub operation: String,
    pub provider: String,
    pub model: String,
    pub app_id: String,
    pub resource_id: String,
}

impl TtftKey {
    fn other() -> Self {
        Self {
            operation: OTHER.into(),
            provider: OTHER.into(),
            model: OTHER.into(),
            app_id: OTHER.into(),
            resource_id: OTHER.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CostKey {
    pub operation: String,
    pub provider: String,
    pub app_id: String,
    pub resource_id: String,
}

impl CostKey {
    fn other() -> Self {
        Self {
            operation: OTHER.into(),
            provider: OTHER.into(),
            app_id: OTHER.into(),
            resource_id: OTHER.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MetricSnapshot {
    pub start_time_unix_nano: u128,
    pub token_usage: BTreeMap<TokenKey, ExplicitHistogram>,
    pub operation_duration: BTreeMap<DurationKey, ExplicitHistogram>,
    pub ttft: BTreeMap<TtftKey, ExplicitHistogram>,
    pub cost_micros: BTreeMap<CostKey, u64>,
}

impl MetricSnapshot {
    pub fn is_empty(&self) -> bool {
        self.token_usage.is_empty()
            && self.operation_duration.is_empty()
            && self.ttft.is_empty()
            && self.cost_micros.is_empty()
    }
}

pub struct GenAiHistograms {
    state: Mutex<MetricSnapshot>,
}

fn observe_hist<K: Ord>(
    map: &mut BTreeMap<K, ExplicitHistogram>,
    key: K,
    overflow: K,
    bounds: &'static [f64],
    val: f64,
) {
    if let Some(h) = map.get_mut(&key) {
        h.observe(val);
    } else if map.len() >= MAX_SERIES {
        map.entry(overflow)
            .or_insert_with(|| ExplicitHistogram::new(bounds))
            .observe(val);
    } else {
        let mut h = ExplicitHistogram::new(bounds);
        h.observe(val);
        map.insert(key, h);
    }
}

fn bump_sum<K: Ord>(map: &mut BTreeMap<K, u64>, key: K, overflow: K, delta: u64) {
    if let Some(v) = map.get_mut(&key) {
        *v = v.saturating_add(delta);
    } else if map.len() >= MAX_SERIES {
        let v = map.entry(overflow).or_insert(0);
        *v = v.saturating_add(delta);
    } else {
        map.insert(key, delta);
    }
}

impl GenAiHistograms {
    pub fn new(start_time_unix_nano: u128) -> Self {
        Self {
            state: Mutex::new(MetricSnapshot {
                start_time_unix_nano,
                token_usage: BTreeMap::new(),
                operation_duration: BTreeMap::new(),
                ttft: BTreeMap::new(),
                cost_micros: BTreeMap::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, MetricSnapshot> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn record_tokens(&self, key: TokenKey, count: i64) {
        if count < 0 {
            return;
        }
        let mut g = self.lock();
        observe_hist(
            &mut g.token_usage,
            key,
            TokenKey::other(),
            TOKEN_USAGE_BOUNDS,
            count as f64,
        );
    }

    pub fn record_duration(&self, key: DurationKey, secs: f64) {
        let mut g = self.lock();
        observe_hist(
            &mut g.operation_duration,
            key,
            DurationKey::other(),
            DURATION_BOUNDS,
            secs,
        );
    }

    pub fn record_ttft(&self, key: TtftKey, secs: f64) {
        let mut g = self.lock();
        observe_hist(&mut g.ttft, key, TtftKey::other(), TTFT_BOUNDS, secs);
    }

    pub fn record_cost_micros(&self, key: CostKey, micros: i64) {
        let Ok(delta) = u64::try_from(micros) else {
            return;
        };
        let mut g = self.lock();
        bump_sum(&mut g.cost_micros, key, CostKey::other(), delta);
    }

    pub fn snapshot(&self) -> MetricSnapshot {
        self.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_histogram_places_buckets_accurately() {
        let mut h = ExplicitHistogram::new(TOKEN_USAGE_BOUNDS);
        h.observe(1.0);
        h.observe(4.0);
        h.observe(5.0);
        h.observe(100_000_000.0);
        assert_eq!(h.total_count, 4);
        assert_eq!(h.counts[0], 1, "<= 1.0");
        assert_eq!(h.counts[1], 1, "<= 4.0");
        assert_eq!(h.counts[2], 1, "<= 16.0");
        assert_eq!(*h.counts.last().expect("overflow"), 1, "> max bound");
    }

    #[test]
    fn series_cap_collapses_overflow_into_other() {
        let h = GenAiHistograms::new(100);
        for i in 0..(MAX_SERIES + 10) {
            h.record_cost_micros(
                CostKey {
                    operation: "chat".into(),
                    provider: "openai".into(),
                    app_id: format!("app-{i}"),
                    resource_id: "m".into(),
                },
                50,
            );
        }
        let snap = h.snapshot();
        assert_eq!(snap.cost_micros.len(), MAX_SERIES + 1);
        assert_eq!(snap.cost_micros.get(&CostKey::other()), Some(&500));
    }
}
