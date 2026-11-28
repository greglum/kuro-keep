//! Bounded in-memory per-key token buckets shared by IP sign-in rate limits, API key RPM
//! limits, and API key TPM limits.

use std::{collections::HashMap, hash::Hash, sync::Mutex, time::Instant};

#[derive(Clone, Copy)]
struct Bucket {
    tokens: f64,
    cap: f64,
    refill_per_sec: f64,
    at: Instant,
}

impl Bucket {
    fn refilled(&self, now: Instant) -> f64 {
        (self.tokens + now.duration_since(self.at).as_secs_f64() * self.refill_per_sec).min(self.cap)
    }
}

/// Reason a token bucket refused a debit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketErr {
    /// The single request costs more than the bucket's full capacity, so waiting cannot help.
    ExceedsCap,
    /// Temporary exhaustion; retry after at least this many seconds.
    RetryAfter(u64),
}

/// Bounded in-memory per-key token buckets with refilled-first, then least-recently-seen eviction.
pub struct TokenBuckets<K> {
    max_entries: usize,
    map: Mutex<HashMap<K, Bucket>>,
}

impl<K: Eq + Hash + Copy> TokenBuckets<K> {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            map: Mutex::default(),
        }
    }

    pub fn len(&self) -> usize {
        self.map.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.map
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(key)
    }

    /// Take one token under `(cap, refill_per_sec)` at `now`, returning `Err(retry_after_secs)`
    /// when empty.
    pub fn take(&self, key: K, cap: f64, refill_per_sec: f64, now: Instant) -> Result<(), u64> {
        match self.take_n(key, 1.0, cap, refill_per_sec, now) {
            Ok(()) => Ok(()),
            Err(BucketErr::RetryAfter(s)) => Err(s),
            Err(BucketErr::ExceedsCap) => Err(1),
        }
    }

    /// Take `cost` tokens under `(cap, refill_per_sec)` at `now`.
    pub fn take_n(
        &self,
        key: K,
        cost: f64,
        cap: f64,
        refill_per_sec: f64,
        now: Instant,
    ) -> Result<(), BucketErr> {
        if cost <= 0.0 {
            return Ok(());
        }
        if cost > cap {
            return Err(BucketErr::ExceedsCap);
        }
        let mut map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= self.max_entries && !map.contains_key(&key) {
            map.retain(|_, b| b.refilled(now) < b.cap);
            if map.len() >= self.max_entries
                && let Some(oldest) = map.iter().min_by_key(|(_, b)| b.at).map(|(k, _)| *k)
            {
                map.remove(&oldest);
            }
        }
        match map.get_mut(&key) {
            Some(b) => {
                b.cap = cap;
                b.refill_per_sec = refill_per_sec;
                b.tokens = b.refilled(now);
                b.at = now;
                if b.tokens >= cost {
                    b.tokens -= cost;
                    Ok(())
                } else if refill_per_sec > 0.0 {
                    let wait = ((cost - b.tokens) / refill_per_sec).ceil().max(1.0) as u64;
                    Err(BucketErr::RetryAfter(wait))
                } else {
                    Err(BucketErr::RetryAfter(1))
                }
            }
            None => {
                map.insert(
                    key,
                    Bucket {
                        tokens: cap - cost,
                        cap,
                        refill_per_sec,
                        at: now,
                    },
                );
                Ok(())
            }
        }
    }

    /// Return `amount` tokens to an existing bucket (clamped to its capacity) when a provisional
    /// debit is rolled back before dispatch.
    pub fn refund(&self, key: K, amount: f64, now: Instant) {
        if amount <= 0.0 {
            return;
        }
        let mut map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(b) = map.get_mut(&key) {
            b.tokens = (b.refilled(now) + amount).min(b.cap);
            b.at = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn take_n_enforces_cap_and_refills() {
        let buckets = TokenBuckets::new(16);
        let t0 = Instant::now();
        // Single request larger than bucket capacity fails immediately as ExceedsCap.
        assert_eq!(
            buckets.take_n(1u32, 601.0, 600.0, 10.0, t0),
            Err(BucketErr::ExceedsCap)
        );
        // Taking 400 leaves 200; next 300 needs 100 tokens -> 10 seconds at 10 tok/sec.
        assert_eq!(buckets.take_n(1u32, 400.0, 600.0, 10.0, t0), Ok(()));
        assert_eq!(
            buckets.take_n(1u32, 300.0, 600.0, 10.0, t0),
            Err(BucketErr::RetryAfter(10))
        );
        // After 10 seconds, 100 tokens refilled -> 300 succeeds.
        assert_eq!(
            buckets.take_n(1u32, 300.0, 600.0, 10.0, t0 + Duration::from_secs(10)),
            Ok(())
        );
    }
}
