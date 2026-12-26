//! Hybrid logical clock (plan, section 4).
//!
//! Three rules matter more than the arithmetic:
//!
//! * A stamp never changes once its operation may have left the device.
//! * A received stamp is never rewritten. Replicas would rewrite it differently and stop
//!   converging. A stamp too far ahead is *held* by [`crate::replica`] until time catches up, and
//!   until then it does not move this clock.
//! * Edits made while the wall clock is demonstrably wrong wait without a stamp.

use crate::ids::ReplicaId;

/// How far ahead of this device's adjusted time a stamp may be. Candidate value, to be fixed
/// before the protocol freezes.
pub const MAX_HLC_DRIFT_MS: u64 = 5 * 60 * 1000;
/// 2026-01-01T00:00:00Z. No Kybisis edit is older, so an earlier wall clock is wrong.
pub const EARLIEST_PLAUSIBLE_MS: u64 = 1_767_225_600_000;

/// Orders field writes. The derived order (milliseconds, counter, replica) is the protocol order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Stamp {
    pub ms: u64,
    pub counter: u32,
    pub replica: ReplicaId,
}

/// What the device knows about time right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeSource {
    /// The operating system's wall clock.
    pub wall_ms: u64,
    /// Server time minus wall time, from a verified HTTPS response. Invalidate it when the wall
    /// clock is set or the device restarts.
    pub offset_ms: Option<i64>,
}

impl TimeSource {
    /// Best estimate of real time, or `None` when the clock is demonstrably wrong.
    pub fn adjusted(&self) -> Option<u64> {
        let ms = match self.offset_ms {
            Some(offset) => self.wall_ms.saturating_add_signed(offset),
            None => self.wall_ms,
        };
        (ms >= EARLIEST_PLAUSIBLE_MS).then_some(ms)
    }

    /// The latest stamp time this device accepts, or `None` while its clock is unusable.
    pub fn horizon(&self) -> Option<u64> {
        self.adjusted()
            .map(|ms| ms.saturating_add(MAX_HLC_DRIFT_MS))
    }
}

/// The clock's high-water mark. Persist it in the same transaction as the write that moved it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hlc {
    pub ms: u64,
    pub counter: u32,
}

impl Hlc {
    /// Issues the next stamp at adjusted time `now_ms`.
    pub fn tick(&mut self, now_ms: u64, replica: ReplicaId) -> Stamp {
        if now_ms > self.ms {
            *self = Hlc {
                ms: now_ms,
                counter: 0,
            };
        } else if self.counter == u32::MAX {
            *self = Hlc {
                ms: self.ms + 1,
                counter: 0,
            };
        } else {
            self.counter += 1;
        }
        Stamp {
            ms: self.ms,
            counter: self.counter,
            replica,
        }
    }

    /// Moves past an accepted stamp, so the next local edit orders after everything seen.
    pub fn observe(&mut self, stamp: Stamp) {
        if (stamp.ms, stamp.counter) > (self.ms, self.counter) {
            *self = Hlc {
                ms: stamp.ms,
                counter: stamp.counter,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = EARLIEST_PLAUSIBLE_MS + 1_000_000;
    const R: ReplicaId = ReplicaId([1; 16]);

    #[test]
    fn stamps_increase_when_the_wall_clock_goes_back() {
        let mut clock = Hlc::default();
        let a = clock.tick(T, R);
        let b = clock.tick(T - 5000, R);
        let c = clock.tick(T, R);
        assert!(a < b && b < c);
    }

    #[test]
    fn a_local_edit_orders_after_an_observed_one() {
        let mut clock = Hlc::default();
        let remote = Stamp {
            ms: T + 60_000,
            counter: 7,
            replica: ReplicaId([9; 16]),
        };
        clock.observe(remote);
        assert!(clock.tick(T, R) > remote);
    }

    #[test]
    fn counter_overflow_moves_to_the_next_millisecond() {
        let mut clock = Hlc {
            ms: T,
            counter: u32::MAX,
        };
        let s = clock.tick(T, R);
        assert_eq!((s.ms, s.counter), (T + 1, 0));
    }

    #[test]
    fn an_impossible_clock_gives_no_time_until_corrected() {
        let mut source = TimeSource {
            wall_ms: 5000,
            offset_ms: None,
        };
        assert_eq!(source.adjusted(), None);
        assert_eq!(source.horizon(), None);
        source.offset_ms = Some((T - 5000) as i64);
        assert_eq!(source.adjusted(), Some(T));
        assert_eq!(source.horizon(), Some(T + MAX_HLC_DRIFT_MS));
    }
}
