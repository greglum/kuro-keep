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
const FLUSH_TX_TIMEOUT: Duration = Duration::from_secs(5);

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

enum ColdReserve {
    Reserved(EgressLease),
    Exhausted,
    RolledOver,
}

/// Active capacity lease for one streamed public response.
pub struct EgressLease {
    counter: Arc<Counter>,
    remaining: u64,
}

impl EgressLease {
    /// Account for `bytes` yielded to the HTTP body stream, shifting at most `remaining` bytes
    /// from `in_flight` to `served` so `served + in_flight` stays bounded by the reserved budget.
    pub fn record(&mut self, bytes: u64) {
        let accounted = bytes.min(self.remaining);
        if accounted == 0 {
            return;
        }
        self.remaining -= accounted;
        let mut st = match self.counter.state.lock() {
            Ok(st) => st,
            Err(e) => e.into_inner(),
        };
        st.in_flight = st.in_flight.saturating_sub(accounted);
        st.served = st.served.saturating_add(accounted);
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
    fence: Option<kernel::serve_fence::ServeFence>,
    counters: RwLock<HashMap<(String, Date), Arc<Counter>>>,
}

fn current_month() -> Date {
    let today = OffsetDateTime::now_utc().date();
    today.replace_day(1).unwrap_or(today)
}

impl Egress {
    /// Construct an egress tracker whose flushes fence PostgreSQL writes on `fence` still holding
    /// its advisory lock through commit.
    pub fn new_fenced(db: PgPool, budget: u64, fence: Option<kernel::serve_fence::ServeFence>) -> Self {
        Self {
            db,
            budget,
            fence,
            counters: RwLock::default(),
        }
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

    fn insert_and_reserve(
        &self,
        app: &str,
        month: Date,
        now_month: impl FnOnce() -> Date,
        stored: u64,
        bytes: u64,
    ) -> ColdReserve {
        let Ok(mut map) = self.counters.write() else {
            tracing::error!("egress lock poisoned");
            return ColdReserve::Exhausted;
        };
        let key = (app.to_owned(), month);
        if let Some(counter) = map.get(&key) {
            return match self.reserve_in(counter, bytes) {
                Some(lease) => ColdReserve::Reserved(lease),
                None => ColdReserve::Exhausted,
            };
        }
        // Sample the current month while holding the write lock so an eviction that already
        // ran after rollover can never be followed by a stale cold insertion.
        if month < now_month() {
            return ColdReserve::RolledOver;
        }
        let counter = Arc::new(Counter {
            state: Mutex::new(CounterState {
                served: stored,
                in_flight: 0,
                flushed: stored,
            }),
        });
        let result = match self.reserve_in(&counter, bytes) {
            Some(lease) => ColdReserve::Reserved(lease),
            None => ColdReserve::Exhausted,
        };
        map.insert(key, counter);
        result
    }

    /// Reserve `bytes` of in-flight capacity for an anonymous response. `None` means the month's
    /// budget is spent or the database is unavailable (fails closed).
    pub async fn try_reserve(&self, app: &str, bytes: u64) -> Option<EgressLease> {
        for _ in 0..2 {
            match self.try_reserve_for_month(app, current_month(), bytes).await {
                ColdReserve::Reserved(lease) => return Some(lease),
                ColdReserve::Exhausted => return None,
                ColdReserve::RolledOver => continue,
            }
        }
        None
    }

    /// Perform lookup and `reserve_in` under the `counters` map lock so month-rollover eviction
    /// cannot remove a counter before a caller reserves against it.
    async fn try_reserve_for_month(&self, app: &str, month: Date, bytes: u64) -> ColdReserve {
        let key = (app.to_owned(), month);
        {
            let Ok(map) = self.counters.read() else {
                tracing::error!("egress lock poisoned");
                return ColdReserve::Exhausted;
            };
            if let Some(counter) = map.get(&key) {
                return match self.reserve_in(counter, bytes) {
                    Some(lease) => ColdReserve::Reserved(lease),
                    None => ColdReserve::Exhausted,
                };
            }
        }
        let stored: Option<i64> =
            match sqlx::query_scalar("SELECT bytes FROM public_egress WHERE app_id = $1 AND month = $2")
                .bind(app)
                .bind(month)
                .fetch_optional(&self.db)
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!(error = %e, "egress counter unavailable");
                    return ColdReserve::Exhausted;
                }
            };
        let stored = stored.unwrap_or(0).max(0) as u64;
        self.insert_and_reserve(app, month, current_month, stored, bytes)
    }

    fn evict_if_finished(&self, app: &str, month: Date, counter: &Arc<Counter>) -> bool {
        let Ok(mut map) = self.counters.write() else {
            return false;
        };
        let key = (app.to_owned(), month);
        let Some(current) = map.get(&key) else {
            return false;
        };
        if !Arc::ptr_eq(current, counter) {
            return false;
        }
        let idle = counter
            .state
            .lock()
            .is_ok_and(|st| st.in_flight == 0 && st.served == st.flushed);
        if idle {
            map.remove(&key);
        }
        idle
    }

    /// Persist every changed counter (`served` bytes only) and drop finished months once written
    /// and drained of in-flight streams. Lock order is strictly `self.counters -> counter.state`.
    pub async fn flush(&self) {
        self.flush_fenced(self.fence).await;
    }

    /// Persist changed counters while `fence` still holds its PostgreSQL advisory lock through
    /// commit.
    pub async fn flush_fenced(&self, fence: Option<kernel::serve_fence::ServeFence>) {
        self.flush_fenced_impl(fence, None).await;
    }

    /// Persist changed counters while `fence` holds its advisory lock, retrying transient database
    /// failures within `retry_window` and stopping immediately on fence loss.
    pub async fn flush_fenced_within(
        &self,
        fence: Option<kernel::serve_fence::ServeFence>,
        retry_window: Duration,
    ) {
        self.flush_fenced_impl(fence, Some(retry_window)).await;
    }

    async fn flush_fenced_impl(
        &self,
        fence: Option<kernel::serve_fence::ServeFence>,
        retry_window: Option<Duration>,
    ) {
        let retry_deadline = retry_window.and_then(|window| tokio::time::Instant::now().checked_add(window));
        let effective_fence = fence.or(self.fence);
        let month = current_month();
        let mut snapshot: Vec<((String, Date), Arc<Counter>)> = match self.counters.read() {
            Ok(m) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            Err(_) => return,
        };
        snapshot.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut pending: Vec<(String, Date, Arc<Counter>, u64)> = snapshot
            .iter()
            .filter_map(|((app, m), c)| {
                let st = c.state.lock().ok()?;
                (st.served != st.flushed).then(|| (app.clone(), *m, Arc::clone(c), st.served))
            })
            .collect();
        while !pending.is_empty() {
            let total = pending.len();
            let mut failed = Vec::new();
            for (idx, (app, m, c, served)) in pending.into_iter().enumerate() {
                let attempt_budget = match retry_deadline {
                    Some(d) => {
                        let r = d.saturating_duration_since(tokio::time::Instant::now());
                        if r.is_zero() {
                            failed.clear();
                            break;
                        }
                        let rem = u32::try_from(total - idx).unwrap_or(1).max(1);
                        let share = r
                            .checked_div(rem)
                            .unwrap_or(r)
                            .max(Duration::from_millis(1))
                            .min(r);
                        FLUSH_TX_TIMEOUT.min(share)
                    }
                    None => FLUSH_TX_TIMEOUT,
                };
                let attempt = async {
                    let Some(mut tx) =
                        kernel::serve_fence::begin_fenced_tx(&self.db, effective_fence, Some(attempt_budget))
                            .await?
                    else {
                        return Ok(false);
                    };
                    sqlx::query(
                        "INSERT INTO public_egress (app_id, month, bytes) VALUES ($1, $2, $3)
                         ON CONFLICT (app_id, month) DO UPDATE
                            SET bytes = GREATEST(public_egress.bytes, EXCLUDED.bytes)",
                    )
                    .bind(&app)
                    .bind(m)
                    .bind(i64::try_from(served).unwrap_or(i64::MAX))
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    Ok::<bool, sqlx::Error>(true)
                };
                match tokio::time::timeout(attempt_budget, attempt).await {
                    Ok(Ok(false)) => {
                        tracing::warn!("skipping egress flush after serve lock loss");
                        return;
                    }
                    Ok(Ok(true)) => {
                        if let Ok(mut st) = c.state.lock() {
                            st.flushed = st.flushed.max(served);
                        }
                    }
                    Ok(Err(e)) => {
                        tracing::error!(error = %e, "egress flush failed");
                        failed.push((app, m, c, served));
                    }
                    Err(_) => {
                        tracing::error!("egress flush timed out");
                        failed.push((app, m, c, served));
                    }
                }
            }
            if failed.is_empty() {
                break;
            }
            let Some(deadline) = retry_deadline else {
                break;
            };
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250).min(left)).await;
            pending = failed;
        }
        for ((app, m), c) in snapshot {
            if m < month {
                self.evict_if_finished(&app, m, &c);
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
    use time::Month;

    fn test_egress(budget: u64) -> (Egress, Arc<Counter>) {
        let db = PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .expect("lazy pool");
        let egress = Egress::new_fenced(db, budget, None);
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
        let (egress, counter) = test_egress(70);
        let mut lease_a = egress.reserve_in(&counter, 20).expect("lease a");
        let mut lease_b = egress.reserve_in(&counter, 50).expect("lease b");
        // Over-recording lease A caps both debit and credit at remaining (20), keeping total <= 70.
        lease_a.record(35);
        assert_eq!(state(&counter), (20, 50, 0));
        drop(lease_a);
        assert_eq!(state(&counter), (20, 50, 0));
        lease_b.record(50);
        drop(lease_b);
        assert_eq!(state(&counter), (70, 0, 0));
        assert!(egress.reserve_in(&counter, 1).is_none());

        let (max_egress, max_counter) = test_egress(u64::MAX);
        let _held = max_egress.reserve_in(&max_counter, 20).expect("held");
        assert!(max_egress.reserve_in(&max_counter, u64::MAX).is_none());
    }

    #[tokio::test]
    async fn month_rollover_eviction_waits_for_in_flight_and_flush() {
        let (egress, counter) = test_egress(100);
        let past_month = Date::from_calendar_date(2020, Month::January, 1).expect("valid date");
        {
            let mut map = egress.counters.write().expect("write counters");
            map.insert(("app-1".to_owned(), past_month), Arc::clone(&counter));
        }

        let ColdReserve::Reserved(mut lease) = egress.try_reserve_for_month("app-1", past_month, 60).await
        else {
            panic!("expected reserved lease for cached month counter");
        };
        assert!(!egress.evict_if_finished("app-1", past_month, &counter));

        lease.record(25);
        drop(lease);
        assert_eq!(state(&counter), (25, 0, 0));
        assert!(!egress.evict_if_finished("app-1", past_month, &counter));

        {
            let mut st = counter.state.lock().expect("state lock");
            st.flushed = st.served;
        }
        assert!(egress.evict_if_finished("app-1", past_month, &counter));
        assert!(
            !egress
                .counters
                .read()
                .expect("read counters")
                .contains_key(&("app-1".to_owned(), past_month))
        );
    }

    #[tokio::test]
    async fn cold_insert_rejects_vacant_past_month_after_rollover() {
        let (egress, live_counter) = test_egress(100);
        let past_month = Date::from_calendar_date(2020, Month::January, 1).expect("past month");
        let next_month = Date::from_calendar_date(2020, Month::February, 1).expect("next month");

        // Evicted / vacant past month must not be recreated from a stale DB snapshot.
        let rolled = egress.insert_and_reserve("app-1", past_month, || next_month, 0, 50);
        assert!(matches!(rolled, ColdReserve::RolledOver));
        assert!(
            !egress
                .counters
                .read()
                .expect("read counters")
                .contains_key(&("app-1".to_owned(), past_month))
        );

        // Current month inserts cleanly with the DB stored count.
        let current = egress.insert_and_reserve("app-1", next_month, || next_month, 40, 50);
        let ColdReserve::Reserved(lease) = current else {
            panic!("expected current month reservation");
        };
        let inserted = egress
            .counters
            .read()
            .expect("read counters")
            .get(&("app-1".to_owned(), next_month))
            .cloned()
            .expect("current month counter present");
        assert_eq!(state(&inserted), (40, 50, 40));
        drop(lease);

        // If a past-month entry is still live in the map (e.g., unflushed), reuse it rather than
        // resetting from a stale stored count.
        {
            let mut st = live_counter.state.lock().expect("state lock");
            st.served = 80;
        }
        egress
            .counters
            .write()
            .expect("write counters")
            .insert(("app-2".to_owned(), past_month), Arc::clone(&live_counter));
        let existing = egress.insert_and_reserve("app-2", past_month, || next_month, 0, 50);
        assert!(matches!(existing, ColdReserve::Exhausted));
        assert_eq!(state(&live_counter), (80, 0, 0));
    }
}
