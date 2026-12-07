//! Per-client token buckets for the unauthenticated sign-in routes, so anonymous traffic cannot
//! turn into unbounded database writes. In memory and per process; the map size is bounded.
//! Native IPv6 clients are keyed by their /64, since one host usually controls a whole /64.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::{Duration, Instant},
};

use kernel::{ApiError, ApiResult, Code, context::RequestCtx, ratelimit::TokenBuckets};

const MAX_CLIENTS: usize = 10_000;

pub(crate) struct RateLimiter {
    burst: u32,
    refill_tokens: u32,
    buckets: TokenBuckets<IpAddr>,
}

/// All sign-in routes: a burst of 10, then one per second.
impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(10, 1, Duration::from_secs(1))
    }
}

fn client_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

impl RateLimiter {
    pub fn new(burst: u32, refill_tokens: u32, period: Duration) -> Self {
        Self {
            burst,
            refill_tokens,
            buckets: TokenBuckets::new(MAX_CLIENTS, period),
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
        self.buckets.take(ip, self.burst, self.refill_tokens, now).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn mapped_addresses_use_ipv4_buckets_and_native_ipv6_uses_prefix_buckets() {
        for (first, second, second_is_allowed) in [
            ("::ffff:203.0.113.1", "::ffff:203.0.113.2", true),
            ("::ffff:203.0.113.1", "203.0.113.1", false),
            ("2001:db8:1:2::1", "2001:db8:1:2:ffff::9", false),
        ] {
            let limiter = RateLimiter::new(1, 0, Duration::from_secs(1));
            let now = Instant::now();
            let first_key = client_key(first.parse().expect("valid first client IP address"));
            let second_key = client_key(second.parse().expect("valid second client IP address"));
            assert!(limiter.take(first_key, now));
            assert!(!limiter.take(first_key, now));
            assert_eq!(
                limiter.take(second_key, now),
                second_is_allowed,
                "first={first}, second={second}"
            );
        }
    }

    #[test]
    fn a_full_map_evicts_the_least_recently_seen_client() {
        // No refill, so the retain pass frees nothing and only eviction makes room.
        let limiter = RateLimiter::new(1, 0, Duration::from_secs(1));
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
        assert_eq!(limiter.buckets.len(), MAX_CLIENTS);
        assert!(
            !limiter.buckets.contains_key(&oldest),
            "the least recently seen client went"
        );
    }
}
