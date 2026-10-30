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
        let now = Instant::now();
        let mut map = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= MAX_CLIENTS && !map.contains_key(&ip) {
            // Forget clients whose bucket has refilled: they hold no state worth keeping.
            map.retain(|_, (t, at)| self.refilled(*t, *at, now) < self.burst);
        }
        let full = map.len() >= MAX_CLIENTS;
        let allowed = match map.get_mut(&ip) {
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
            // Still full of active clients: refuse newcomers rather than grow without bound.
            None if full => false,
            None => {
                map.insert(ip, (self.burst - 1.0, now));
                true
            }
        };
        if allowed {
            Ok(())
        } else {
            Err(ApiError::with_message(
                Code::Overloaded,
                "Too many sign-in attempts. Try again shortly.",
            ))
        }
    }
}
