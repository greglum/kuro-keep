#![deny(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::float_arithmetic,
    clippy::indexing_slicing
)]

//! Bounded in-memory per-key token buckets shared by IP sign-in rate limits, API key RPM
//! limits, and API key TPM limits.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
struct Bucket {
    // One token is worth one refill period in nanoseconds. Each elapsed nanosecond
    // earns refill_tokens credits, so even slow rates retain their fractional tokens.
    credits: u128,
    capacity: u128,
    refill_tokens: u32,
    at: Instant,
}

impl Bucket {
    fn refilled(&self, now: Instant) -> u128 {
        let elapsed = now.saturating_duration_since(self.at).as_nanos();
        self.credits
            .saturating_add(elapsed.saturating_mul(u128::from(self.refill_tokens)))
            .min(self.capacity)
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
    period_ns: u128,
    map: Mutex<HashMap<K, Bucket>>,
}

impl<K: Eq + Hash + Copy> TokenBuckets<K> {
    pub fn new(max_entries: usize, refill_period: Duration) -> Self {
        assert!(!refill_period.is_zero(), "refill period must be positive");
        Self {
            max_entries,
            period_ns: refill_period.as_nanos(),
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

    /// Take one token under `(cap, refill_tokens)` at `now`, returning remaining whole tokens on
    /// success or `Err(retry_after_secs)` when empty.
    pub fn take_returning_remaining(
        &self,
        key: K,
        cap: u32,
        refill_tokens: u32,
        now: Instant,
    ) -> Result<u32, u64> {
        match self.take_n_inner(key, 1, cap, refill_tokens, now) {
            Ok(rem) => Ok(rem),
            Err(BucketErr::RetryAfter(s)) => Err(s),
            Err(BucketErr::ExceedsCap) => Err(1),
        }
    }

    /// Take one token under `(cap, refill_tokens)` at `now`, returning `Err(retry_after_secs)`
    /// when empty.
    pub fn take(&self, key: K, cap: u32, refill_tokens: u32, now: Instant) -> Result<(), u64> {
        self.take_returning_remaining(key, cap, refill_tokens, now)
            .map(|_| ())
    }

    /// Take `cost` tokens under `(cap, refill_tokens)` at `now`.
    pub fn take_n(
        &self,
        key: K,
        cost: u64,
        cap: u32,
        refill_tokens: u32,
        now: Instant,
    ) -> Result<(), BucketErr> {
        self.take_n_inner(key, cost, cap, refill_tokens, now).map(|_| ())
    }

    fn take_n_inner(
        &self,
        key: K,
        cost: u64,
        cap: u32,
        refill_tokens: u32,
        now: Instant,
    ) -> Result<u32, BucketErr> {
        if cost == 0 {
            return Ok(self.whole_remaining(&key, now).unwrap_or(cap));
        }
        if cost > u64::from(cap) {
            return Err(BucketErr::ExceedsCap);
        }
        let capacity = u128::from(cap).saturating_mul(self.period_ns);
        let debit = u128::from(cost).saturating_mul(self.period_ns);
        let mut map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= self.max_entries && !map.contains_key(&key) {
            map.retain(|_, b| b.refilled(now) < b.capacity);
            if map.len() >= self.max_entries
                && let Some(oldest) = map.iter().min_by_key(|(_, b)| b.at).map(|(k, _)| *k)
            {
                map.remove(&oldest);
            }
        }
        let whole_left = |credits: u128| -> u32 {
            let whole = credits.checked_div(self.period_ns).unwrap_or(0);
            u32::try_from(whole).unwrap_or(u32::MAX)
        };
        match map.get_mut(&key) {
            Some(b) => {
                b.capacity = capacity;
                b.refill_tokens = refill_tokens;
                b.credits = b.refilled(now);
                b.at = b.at.max(now);
                if let Some(remaining) = b.credits.checked_sub(debit) {
                    b.credits = remaining;
                    Ok(whole_left(remaining))
                } else if refill_tokens > 0 {
                    let wait_ns = debit
                        .saturating_sub(b.credits)
                        .div_ceil(u128::from(refill_tokens));
                    let seconds = wait_ns.div_ceil(1_000_000_000);
                    Err(BucketErr::RetryAfter(u64::try_from(seconds).unwrap_or(u64::MAX)))
                } else {
                    Err(BucketErr::RetryAfter(1))
                }
            }
            None => {
                let remaining = capacity.saturating_sub(debit);
                map.insert(
                    key,
                    Bucket {
                        credits: remaining,
                        capacity,
                        refill_tokens,
                        at: now,
                    },
                );
                Ok(whole_left(remaining))
            }
        }
    }

    /// Whole tokens left after refill at `now`. `None` when the key has no bucket.
    pub fn whole_remaining(&self, key: &K, now: Instant) -> Option<u32> {
        let map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        let bucket = map.get(key)?;
        let whole = bucket.refilled(now).checked_div(self.period_ns)?;
        u32::try_from(whole).ok()
    }

    /// Seconds until one whole token is available when `key`'s bucket is currently empty.
    /// Returns `None` when the key has no bucket or already has at least one whole token.
    pub fn retry_after_secs(&self, key: &K, now: Instant) -> Option<u64> {
        let map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        let bucket = map.get(key)?;
        let credits = bucket.refilled(now);
        if credits >= self.period_ns {
            return None;
        }
        if bucket.refill_tokens == 0 {
            return Some(1);
        }
        let wait_ns = self
            .period_ns
            .saturating_sub(credits)
            .div_ceil(u128::from(bucket.refill_tokens));
        let seconds = wait_ns.div_ceil(1_000_000_000);
        Some(u64::try_from(seconds).unwrap_or(u64::MAX).max(1))
    }

    /// Return `amount` tokens to an existing bucket (clamped to its capacity) when a provisional
    /// debit is rolled back before dispatch.
    pub fn refund(&self, key: K, amount: u64, now: Instant) {
        if amount == 0 {
            return;
        }
        let mut map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(b) = map.get_mut(&key) {
            let credit = u128::from(amount).saturating_mul(self.period_ns);
            b.credits = b.refilled(now).saturating_add(credit).min(b.capacity);
            b.at = b.at.max(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn failed_debits_retain_fractional_refills() {
        let buckets = TokenBuckets::new(1, Duration::from_secs(60));
        let start = Instant::now();
        assert_eq!(buckets.retry_after_secs(&999, start), None);
        assert!(!buckets.contains_key(&999));
        assert_eq!(buckets.take(1, 1, 7, start), Ok(()));
        let at = |ms| {
            start
                .checked_add(Duration::from_millis(ms))
                .expect("test instant")
        };
        assert_eq!(buckets.retry_after_secs(&1, at(1_000)), Some(8));
        assert_eq!(buckets.take(1, 1, 7, at(1_000)), Err(8));
        assert_eq!(buckets.retry_after_secs(&1, at(8_571)), Some(1));
        assert_eq!(buckets.take(1, 1, 7, at(8_571)), Err(1));
        assert_eq!(buckets.retry_after_secs(&1, at(8_572)), None);
        assert_eq!(buckets.take(1, 1, 7, at(8_572)), Ok(()));
    }

    #[test]
    fn take_n_enforces_cap_and_refills() {
        let buckets = TokenBuckets::new(16, Duration::from_secs(60));
        let t0 = Instant::now();
        // Single request larger than bucket capacity fails immediately as ExceedsCap.
        assert_eq!(
            buckets.take_n(1u32, 601, 600, 600, t0),
            Err(BucketErr::ExceedsCap)
        );
        // Taking 400 leaves 200; next 300 needs 100 tokens -> 10 seconds at 10 tok/sec.
        assert_eq!(buckets.take_n(1u32, 400, 600, 600, t0), Ok(()));
        assert_eq!(
            buckets.take_n(1u32, 300, 600, 600, t0),
            Err(BucketErr::RetryAfter(10))
        );
        // After 10 seconds, 100 tokens refilled -> 300 succeeds.
        assert_eq!(
            buckets.take_n(
                1u32,
                300,
                600,
                600,
                t0.checked_add(Duration::from_secs(10)).expect("test instant")
            ),
            Ok(())
        );
    }

    #[test]
    fn take_returning_remaining_reports_atomic_remainder() {
        let buckets = TokenBuckets::new(8, Duration::from_secs(60));
        let t0 = Instant::now();
        assert_eq!(buckets.take_returning_remaining(1u32, 3, 3, t0), Ok(2));
        assert_eq!(buckets.take_returning_remaining(1u32, 3, 3, t0), Ok(1));
        assert_eq!(buckets.take_returning_remaining(1u32, 3, 3, t0), Ok(0));
        assert!(buckets.take_returning_remaining(1u32, 3, 3, t0).is_err());
    }
}
