//! Public egress guard: static bytes served for public apps, and cookieless preview files, per
//! app per UTC calendar month. Counting is an in-memory atomic; totals are loaded from
//! `public_egress` on first use and flushed back every 15 seconds and on shutdown
//! (`Handle::flush`). One serving instance owns the counters, so a flush writes the total.

use std::{
    collections::HashMap,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use sqlx::PgPool;
use time::{Date, OffsetDateTime};

pub const FLUSH_EVERY: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Counter {
    total: AtomicU64,
    flushed: AtomicU64,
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
                    total: AtomicU64::new(stored),
                    flushed: AtomicU64::new(stored),
                })
            })
            .clone())
    }

    /// Reserve `bytes` for an anonymous response. False means the month's budget is spent.
    /// A database failure fails closed for public traffic.
    pub async fn try_consume(&self, app: &str, bytes: u64) -> bool {
        let counter = match self.counter(app, current_month()).await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "egress counter unavailable");
                return false;
            }
        };
        let mut current = counter.total.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_add(bytes);
            if next > self.budget {
                return false;
            }
            match counter
                .total
                .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(seen) => current = seen,
            }
        }
    }

    /// Persist every changed counter and drop finished months once written.
    pub async fn flush(&self) {
        let month = current_month();
        let snapshot: Vec<((String, Date), Arc<Counter>)> = match self.counters.read() {
            Ok(m) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            Err(_) => return,
        };
        for ((app, m), c) in snapshot {
            let total = c.total.load(Ordering::Relaxed);
            if total != c.flushed.load(Ordering::Relaxed) {
                let written = sqlx::query(
                    "INSERT INTO public_egress (app_id, month, bytes) VALUES ($1, $2, $3)
                     ON CONFLICT (app_id, month) DO UPDATE
                        SET bytes = GREATEST(public_egress.bytes, EXCLUDED.bytes)",
                )
                .bind(&app)
                .bind(m)
                .bind(i64::try_from(total).unwrap_or(i64::MAX))
                .execute(&self.db)
                .await;
                match written {
                    Ok(_) => c.flushed.store(total, Ordering::Relaxed),
                    Err(e) => {
                        tracing::error!(error = %e, "egress flush failed");
                        continue;
                    }
                }
            }
            if m < month
                && let Ok(mut map) = self.counters.write()
            {
                map.remove(&(app, m));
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
