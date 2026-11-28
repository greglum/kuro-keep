//! Per-client token buckets for the unauthenticated sign-in routes, so anonymous traffic cannot
//! turn into unbounded database writes. In memory and per process; the map size is bounded.
//! IPv6 clients are keyed by their /64, since one host usually controls a whole /64.

use std::{
    collections::HashMap,
    hash::Hash,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Mutex,
    time::Instant,
};

use kernel::{ApiError, ApiResult, Code, context::RequestCtx};

const MAX_CLIENTS: usize = 10_000;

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

/// Bounded in-memory per-key token buckets with refilled-first, then least-recently-seen eviction.
pub(crate) struct TokenBuckets<K> {
    max_entries: usize,
    map: Mutex<HashMap<K, Bucket>>,
}

impl<K: Eq + Hash + Copy> TokenBuckets<K> {
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            map: Mutex::default(),
        }
    }

    /// Take one token under `(cap, refill_per_sec)` at `now`, returning `Err(retry_after_secs)` when empty.
    pub(crate) fn take(&self, key: K, cap: f64, refill_per_sec: f64, now: Instant) -> Result<(), u64> {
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
                if b.tokens >= 1.0 {
                    b.tokens -= 1.0;
                    Ok(())
                } else if refill_per_sec > 0.0 {
                    Err(((1.0 - b.tokens) / refill_per_sec).ceil().max(1.0) as u64)
                } else {
                    Err(1)
                }
            }
            None => {
                map.insert(
                    key,
                    Bucket {
                        tokens: cap - 1.0,
                        cap,
                        refill_per_sec,
                        at: now,
                    },
                );
                Ok(())
            }
        }
    }
}

pub(crate) struct RateLimiter {
    burst: f64,
    refill_per_sec: f64,
    buckets: TokenBuckets<IpAddr>,
}

/// All sign-in routes: a burst of 10, then one per second.
impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(10.0, 1.0)
    }
}

fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

impl RateLimiter {
    pub fn new(burst: f64, refill_per_sec: f64) -> Self {
        Self {
            burst,
            refill_per_sec,
            buckets: TokenBuckets::new(MAX_CLIENTS),
        }
    }

    /// Take one token for this client, or refuse with `overloaded`. Requests without a known
    /// client address share one bucket.
    pub fn check(&self, ctx: &RequestCtx) -> ApiResult<()> {
        let ip = client_key(ctx.client_ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        if self.take(ip, Instant::now()) {
            Ok(())
        } else {
            Err(ApiError::with_message(
                Code::Overloaded,
                "Too many sign-in attempts. Try again shortly.",
            ))
        }
    }

    fn take(&self, ip: IpAddr, now: Instant) -> bool {
        self.buckets
            .take(ip, self.burst, self.refill_per_sec, now)
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_full_map_evicts_the_least_recently_seen_client() {
        // No refill, so the retain pass frees nothing and only eviction makes room.
        let limiter = RateLimiter::new(1.0, 0.0);
        let start = Instant::now();
        for i in 0..MAX_CLIENTS as u32 {
            let ip = IpAddr::V4(Ipv4Addr::from(i + 1));
            assert!(limiter.take(ip, start + Duration::from_micros(u64::from(i))));
        }
        let oldest = IpAddr::V4(Ipv4Addr::from(1));
        let operator = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        let later = start + Duration::from_secs(1);
        assert!(
            limiter.take(operator, later),
            "a newcomer gets in while the map is full"
        );
        assert!(!limiter.take(operator, later), "and keeps its own bucket");
        let map = limiter.buckets.map.lock().expect("lock");
        assert_eq!(map.len(), MAX_CLIENTS);
        assert!(!map.contains_key(&oldest), "the least recently seen client went");
    }
}
