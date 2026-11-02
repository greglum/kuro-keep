//! Per-client token buckets for the unauthenticated sign-in routes, so anonymous traffic cannot
//! turn into unbounded database writes. In memory and per process; the map size is bounded.
//! IPv6 clients are keyed by their /64, since one host usually controls a whole /64.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Mutex,
    time::Instant,
};

use kernel::{ApiError, ApiResult, Code, context::RequestCtx};

const MAX_CLIENTS: usize = 10_000;

pub(crate) struct RateLimiter {
    burst: f64,
    refill_per_sec: f64,
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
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
            buckets: Mutex::default(),
        }
    }

    fn refilled(&self, tokens: f64, at: Instant, now: Instant) -> f64 {
        (tokens + now.duration_since(at).as_secs_f64() * self.refill_per_sec).min(self.burst)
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

    /// The bucket logic for one client key at `now`.
    ///
    /// A full map first forgets clients whose bucket has refilled (they hold no state worth
    /// keeping), then, if still full, the least recently seen client. Newcomers are never refused
    /// for lack of room, so filling the map cannot lock an operator out of sign-in. The cost: a
    /// flood from many addresses can reset other clients' buckets early.
    fn take(&self, ip: IpAddr, now: Instant) -> bool {
        let mut map = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= MAX_CLIENTS && !map.contains_key(&ip) {
            map.retain(|_, (t, at)| self.refilled(*t, *at, now) < self.burst);
            if map.len() >= MAX_CLIENTS
                && let Some(oldest) = map.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| *k)
            {
                map.remove(&oldest);
            }
        }
        match map.get_mut(&ip) {
            Some((tokens, at)) => {
                *tokens = self.refilled(*tokens, *at, now);
                *at = now;
                if *tokens >= 1.0 {
                    *tokens -= 1.0;
                    true
                } else {
                    false
                }
            }
            None => {
                map.insert(ip, (self.burst - 1.0, now));
                true
            }
        }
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
        let map = limiter.buckets.lock().expect("lock");
        assert_eq!(map.len(), MAX_CLIENTS);
        assert!(!map.contains_key(&oldest), "the least recently seen client went");
    }
}
