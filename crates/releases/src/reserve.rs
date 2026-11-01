//! Disk room and receive slots promised to release uploads in progress in this process, so
//! concurrent uploads cannot together fill the data volume (PostgreSQL shares it) and one
//! publisher's slow bodies cannot hold every slot. A body being received holds the compressed
//! limit until it is on disk; the extraction under the staging lock holds the unpacked limit
//! until it finishes. Free disk already counts bytes they have written, so the sum over-counts
//! while they run: refusing early is the safe side.

use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use kernel::{ApiError, ApiResult};
use uuid::Uuid;

use crate::db;

/// Bodies received at once by this server, and by one principal. A trickling 1 GiB body may hold
/// its slot for about 17 minutes (`upload_deadline`), so these bound how long others wait.
pub(crate) const MAX_BODIES: u32 = 4;
pub(crate) const MAX_BODIES_PER_PRINCIPAL: u32 = 2;

/// What is asking for room.
pub(crate) enum Claim {
    /// A request body about to be received, for this principal (`None`: the CLI).
    Body(Option<Uuid>),
    /// The extraction under the staging lock.
    Extraction,
}

/// Why a reservation was refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Too many bodies are arriving (`503 overloaded`).
    Busy,
    /// Free disk does not cover it (`503 storage_pressure`).
    NoRoom,
}

#[derive(Default)]
struct Held {
    bytes: u64,
    bodies: HashMap<Option<Uuid>, u32>,
}

pub(crate) struct DiskReservations {
    held: Mutex<Held>,
    free_disk: fn(&Path) -> io::Result<u64>,
}

impl Default for DiskReservations {
    fn default() -> Self {
        Self::new(db::free_disk_bytes, 0)
    }
}

/// Room or a slot held until dropped.
pub(crate) struct Reservation {
    pool: Arc<DiskReservations>,
    bytes: u64,
    body: Option<Option<Uuid>>,
}

/// Free disk covers `bytes` on top of `min_free` and everything already held. A sum past `u64`
/// never fits.
fn fits(free: u64, min_free: u64, held: u64, bytes: u64) -> bool {
    min_free
        .checked_add(held)
        .and_then(|n| n.checked_add(bytes))
        .is_some_and(|needed| free >= needed)
}

/// Another body may start, given the bodies arriving in all and for its principal.
fn body_slot_free(total: u32, mine: u32) -> bool {
    total < MAX_BODIES && mine < MAX_BODIES_PER_PRINCIPAL
}

impl DiskReservations {
    /// `slack` bytes are held from the start and never released: the CLI, which cannot see the
    /// server's reservations, holds one body's worth.
    pub fn new(free_disk: fn(&Path) -> io::Result<u64>, slack: u64) -> Self {
        Self {
            held: Mutex::new(Held {
                bytes: slack,
                bodies: HashMap::new(),
            }),
            free_disk,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        // The guarded values are plain counters, so a panic elsewhere cannot leave them torn.
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserve `bytes` for `claim` when a body slot is free (bodies only) and free disk under
    /// `dir` covers `bytes` on top of `min_free` and every reservation still held. Checking and
    /// reserving happen under one lock, so two uploads cannot both claim the same room.
    pub fn reserve(
        self: &Arc<Self>,
        dir: &Path,
        min_free: u64,
        bytes: u64,
        claim: Claim,
    ) -> ApiResult<Result<Reservation, Refused>> {
        let mut held = self.lock();
        let body = match claim {
            Claim::Body(who) => {
                let total = held.bodies.values().sum();
                let mine = held.bodies.get(&who).copied().unwrap_or(0);
                if !body_slot_free(total, mine) {
                    return Ok(Err(Refused::Busy));
                }
                Some(who)
            }
            Claim::Extraction => None,
        };
        let free = (self.free_disk)(dir).map_err(ApiError::internal)?;
        if !fits(free, min_free, held.bytes, bytes) {
            return Ok(Err(Refused::NoRoom));
        }
        held.bytes = held.bytes.saturating_add(bytes);
        if let Some(who) = body {
            *held.bodies.entry(who).or_default() += 1;
        }
        Ok(Ok(Reservation {
            pool: self.clone(),
            bytes,
            body,
        }))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut held = self.pool.lock();
        held.bytes = held.bytes.saturating_sub(self.bytes);
        if let Some(who) = self.body
            && let Some(n) = held.bodies.get_mut(&who)
        {
            *n -= 1;
            if *n == 0 {
                held.bodies.remove(&who);
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn fits_counts_min_free_held_and_request() {
        for (free, min_free, held, bytes, want) in [
            (10, 2, 3, 5, true),
            (9, 2, 3, 5, false),
            (10, 2, 0, 8, true),
            (u64::MAX, u64::MAX, 1, 1, false),
        ] {
            assert_eq!(
                fits(free, min_free, held, bytes),
                want,
                "{free} {min_free} {held} {bytes}"
            );
        }
    }

    #[test]
    fn body_slots_cap_per_principal_and_in_all() {
        for (total, mine, want) in [
            (0, 0, true),
            (1, 1, true),
            (2, 2, false),
            (3, 0, true),
            (4, 0, false),
        ] {
            assert_eq!(body_slot_free(total, mine), want, "{total} {mine}");
        }
    }

    const GIB: u64 = 1 << 30;

    fn six_gib(_: &Path) -> io::Result<u64> {
        Ok(6 * GIB)
    }

    /// With the free-disk probe stubbed: a body still arriving keeps a second one out of room it
    /// would fit alone, slots cap per principal and in all, and dropping releases both.
    #[test]
    fn reservations_hold_room_and_slots_until_dropped() {
        let pool = Arc::new(DiskReservations::new(six_gib, 0));
        let dir = Path::new("/unused");
        let body = |who| pool.reserve(dir, 2 * GIB, 3 * GIB, Claim::Body(who)).unwrap();
        let (a, b) = (Some(Uuid::now_v7()), Some(Uuid::now_v7()));
        let first = body(a).unwrap();
        assert_eq!(body(b).err(), Some(Refused::NoRoom));
        drop(first);
        let again = body(b).unwrap();
        drop(again);

        let small = |who| pool.reserve(dir, 0, 1, Claim::Body(who)).unwrap();
        let held: Vec<_> = [a, a].into_iter().map(|w| small(w).unwrap()).collect();
        assert_eq!(small(a).err(), Some(Refused::Busy));
        let more: Vec<_> = [b, None].into_iter().map(|w| small(w).unwrap()).collect();
        assert_eq!(small(Some(Uuid::now_v7())).err(), Some(Refused::Busy));
        assert!(pool.reserve(dir, 0, 1, Claim::Extraction).unwrap().is_ok());
        drop((held, more));
        assert!(small(a).is_ok());
    }

    #[test]
    fn slack_is_held_from_the_start() {
        let pool = Arc::new(DiskReservations::new(six_gib, GIB));
        let dir = Path::new("/unused");
        assert_eq!(
            pool.reserve(dir, 2 * GIB, 4 * GIB, Claim::Extraction)
                .unwrap()
                .err(),
            Some(Refused::NoRoom)
        );
        assert!(
            pool.reserve(dir, 2 * GIB, 3 * GIB, Claim::Extraction)
                .unwrap()
                .is_ok()
        );
    }
}
