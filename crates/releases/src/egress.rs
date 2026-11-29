//! Public egress guard: static bytes served for public apps, and cookieless preview files, per
//! app per UTC calendar month. Reservations track `in_flight` bytes before streaming; only bytes
//! yielded to the HTTP body advance `served`, and dropping an aborted stream refunds unyielded
//! `in_flight` bytes. Totals are loaded from `public_egress` on first use and flushed back every
//! 15 seconds and on shutdown (`Handle::flush`). One serving instance owns the counters, so a
//! flush writes `served`.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use sqlx::PgPool;
use time::{Date, OffsetDateTime};

pub const FLUSH_EVERY: Duration = Duration::from_secs(15);

#[derive(Default)]
struct CounterState {
    served: u64,
    in_flight: u64,
    flushed: u64,
}

#[derive(Default)]
struct Counter {
    state: Mutex<CounterState>,
}

/// Active capacity lease for one streamed public response.
pub struct EgressLease {
    counter: Arc<Counter>,
    remaining: u64,
}

impl EgressLease {
    /// Account for `bytes` yielded to the HTTP body stream, shifting up to `remaining` from
    /// `in_flight` to `served`.
    pub fn record(&mut self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let released = bytes.min(self.remaining);
        self.remaining -= released;
        let mut st = match self.counter.state.lock() {
            Ok(st) => st,
            Err(e) => e.into_inner(),
        };
        st.in_flight = st.in_flight.saturating_sub(released);
        st.served = st.served.saturating_add(bytes);
    }

    /// Release any unyielded `in_flight` bytes back to the app's budget.
    pub fn release(&mut self) {
        if self.remaining == 0 {
            return;
        }
        let released = self.remaining;
        self.remaining = 0;
        let mut st = match self.counter.state.lock() {
            Ok(st) => st,
            Err(e) => e.into_inner(),
        };
        st.in_flight = st.in_flight.saturating_sub(released);
    }
}

impl Drop for EgressLease {
    fn drop(&mut self) {
        self.release();
    }
}

pub struct Egress {
    db: PgPool,
    budget: u64,
    counters: RwLock<HashMap<(String, Date), Arc<Counter>>>,
}

fn current_month() -> Date {
    let today = OffsetDateTime::now_utc().date();
    today.replace_day(1).unwrap_or(today)
}

impl Egress {
    pub fn new(db: PgPool, budget: u64) -> Self {
        Self {
            db,
            budget,
            counters: RwLock::default(),
        }
    }

    async fn counter(&self, app: &str, month: Date) -> Result<Arc<Counter>, sqlx::Error> {
        let key = (app.to_owned(), month);
        if let Some(c) = self.counters.read().ok().and_then(|m| m.get(&key).cloned()) {
            return Ok(c);
        }
        let stored: Option<i64> =
            sqlx::query_scalar("SELECT bytes FROM public_egress WHERE app_id = $1 AND month = $2")
                .bind(app)
                .bind(month)
                .fetch_optional(&self.db)
                .await?;
        let stored = stored.unwrap_or(0).max(0) as u64;
        let mut map = self
            .counters
            .write()
            .map_err(|_| sqlx::Error::Protocol("egress lock poisoned".into()))?;
        Ok(map
            .entry(key)
            .or_insert_with(|| {
                Arc::new(Counter {
                    state: Mutex::new(CounterState {
                        served: stored,
                        in_flight: 0,
                        flushed: stored,
                    }),
                })
            })
            .clone())
    }

    fn reserve_in(&self, counter: &Arc<Counter>, bytes: u64) -> Option<EgressLease> {
        let Ok(mut st) = counter.state.lock() else {
            tracing::error!("egress counter lock poisoned");
            return None;
        };
        let used = st.served.checked_add(st.in_flight)?;
        let next = used.checked_add(bytes)?;
        if next > self.budget {
            return None;
        }
        st.in_flight = st.in_flight.saturating_add(bytes);
        Some(EgressLease {
            counter: Arc::clone(counter),
            remaining: bytes,
        })
    }

    /// Reserve `bytes` of in-flight capacity for an anonymous response. `None` means the month's
    /// budget is spent or the database is unavailable (fails closed).
    pub async fn try_reserve(&self, app: &str, bytes: u64) -> Option<EgressLease> {
        let counter = match self.counter(app, current_month()).await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "egress counter unavailable");
                return None;
            }
        };
        self.reserve_in(&counter, bytes)
    }

    /// Persist every changed counter (`served` bytes only) and drop finished months once written
    /// and drained of in-flight streams. Lock order is strictly `self.counters -> counter.state`.
    pub async fn flush(&self) {
        let month = current_month();
        let snapshot: Vec<((String, Date), Arc<Counter>)> = match self.counters.read() {
            Ok(m) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            Err(_) => return,
        };
        for ((app, m), c) in snapshot {
            let (served, flushed) = match c.state.lock() {
                Ok(st) => (st.served, st.flushed),
                Err(_) => continue,
            };
            if served != flushed {
                let written = sqlx::query(
                    "INSERT INTO public_egress (app_id, month, bytes) VALUES ($1, $2, $3)
                     ON CONFLICT (app_id, month) DO UPDATE
                        SET bytes = GREATEST(public_egress.bytes, EXCLUDED.bytes)",
                )
                .bind(&app)
                .bind(m)
                .bind(i64::try_from(served).unwrap_or(i64::MAX))
                .execute(&self.db)
                .await;
                match written {
                    Ok(_) => {
                        if let Ok(mut st) = c.state.lock() {
                            st.flushed = st.flushed.max(served);
                        }
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "egress flush failed");
                        continue;
                    }
                }
            }
            if m < month
                && let Ok(mut map) = self.counters.write()
            {
                let evict = c
                    .state
                    .lock()
                    .is_ok_and(|st| st.in_flight == 0 && st.served == st.flushed);
                if evict {
                    map.remove(&(app, m));
                }
            }
        }
    }

    /// Flush on a fixed interval for the life of the process.
    pub fn spawn_flusher(self: &Arc<Self>) {
        let egress = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(FLUSH_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(e) = egress.upgrade() else { return };
                e.flush().await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    fn test_egress(budget: u64) -> (Egress, Arc<Counter>) {
        let db = PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .expect("lazy pool");
        let egress = Egress::new(db, budget);
        let counter = Arc::new(Counter::default());
        (egress, counter)
    }

    fn state(counter: &Counter) -> (u64, u64, u64) {
        let st = counter.state.lock().expect("state lock");
        (st.served, st.in_flight, st.flushed)
    }

    #[tokio::test]
    async fn aborted_lease_refunds_all_in_flight_without_burning_served() {
        let (egress, counter) = test_egress(100);
        for _ in 0..10 {
            let lease = egress.reserve_in(&counter, 80).expect("within budget");
            assert_eq!(state(&counter), (0, 80, 0));
            drop(lease);
            assert_eq!(state(&counter), (0, 0, 0));
        }
        assert!(egress.reserve_in(&counter, 100).is_some());
    }

    #[tokio::test]
    async fn partial_record_commits_only_yielded_bytes_and_refunds_remainder() {
        let (egress, counter) = test_egress(100);
        let mut lease = egress.reserve_in(&counter, 80).expect("within budget");
        lease.record(30);
        assert_eq!(state(&counter), (30, 50, 0));
        drop(lease);
        assert_eq!(state(&counter), (30, 0, 0));

        // Remaining budget is 70 bytes.
        assert!(egress.reserve_in(&counter, 71).is_none());
        let mut second = egress.reserve_in(&counter, 70).expect("fits remaining 70");
        second.record(70);
        drop(second);
        assert_eq!(state(&counter), (100, 0, 0));
    }

    #[tokio::test]
    async fn concurrent_in_flight_cap_blocks_excess_until_dropped() {
        let (egress, counter) = test_egress(100);
        let first = egress.reserve_in(&counter, 60).expect("first fits");
        assert!(egress.reserve_in(&counter, 50).is_none());
        let mut second = egress.reserve_in(&counter, 40).expect("second fits");
        assert_eq!(state(&counter), (0, 100, 0));
        drop(first);
        assert_eq!(state(&counter), (0, 40, 0));
        second.record(40);
        drop(second);
        assert_eq!(state(&counter), (40, 0, 0));
        assert!(egress.reserve_in(&counter, 60).is_some());
    }

    #[tokio::test]
    async fn overflow_and_over_record_preserve_accounting_invariants() {
        let (egress, counter) = test_egress(u64::MAX);
        let mut lease_a = egress.reserve_in(&counter, 20).expect("lease a");
        let lease_b = egress.reserve_in(&counter, 50).expect("lease b");
        assert!(egress.reserve_in(&counter, u64::MAX).is_none());
        // Over-recording lease A must not consume lease B's in_flight allocation.
        lease_a.record(35);
        assert_eq!(state(&counter), (35, 50, 0));
        drop(lease_a);
        assert_eq!(state(&counter), (35, 50, 0));
        drop(lease_b);
        assert_eq!(state(&counter), (35, 0, 0));
    }
}
