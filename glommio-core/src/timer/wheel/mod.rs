//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! A hierarchical timing wheel with stable handles.
//!
//! Entries live in a slab; the wheel's slots hold indices into it. Cascading
//! therefore moves four-byte indices between slots rather than whole entries,
//! and a handle stays valid for an entry's whole life however many times it
//! moves, which is what makes cancellation an array index rather than a
//! lookup.
//!
//! The wheel never reads the clock. [`TimingWheel::advance_to`] is told what
//! time it is, so the whole structure is testable without waiting and a caller
//! with its own time source (a `std::time::Instant` clock, a bare-metal
//! hardware counter, or a deterministic simulation clock) can drive it.
//!
//! What the wheel decides for itself and what the caller decides is spelled out
//! in [`Policy`]: the level layout, which way a deadline between two ticks is
//! rounded, and how much work answering "what is due next" is worth.

#[cfg(test)]
mod contract_tests;
mod mask;
#[cfg(test)]
mod matrix_tests;
mod policy;
mod slab;
mod timing;

pub use policy::{CoarseQuery, Millis, Overflow, Policy, Rounding};
pub use slab::Key;
pub use timing::TimingWheel;

#[cfg(test)]
mod readme_examples {
    use super::{Millis, Policy, Rounding, TimingWheel};
    use crate::time::{MonotonicInstant, NanosInstant};
    use core::time::Duration;

    /// Nothing is due yet and the wheel says when to come back; then the read
    /// completes and withdraws its timeout before it fires.
    #[test]
    fn insert_then_withdraw_before_it_fires() {
        let start = NanosInstant::ZERO;
        let mut wheel: TimingWheel<&str, Millis, NanosInstant> = TimingWheel::starting_at(start);

        let key = wheel.insert(start.checked_add(Duration::from_secs(30)).unwrap(), "read");
        wheel.advance_to(start.checked_add(Duration::from_millis(5)).unwrap());
        assert_eq!(wheel.drain_expired().count(), 0);
        assert!(wheel.next_expiry().is_some());

        assert_eq!(wheel.remove(key), Some("read"));
        assert_eq!(wheel.next_expiry(), None);
    }

    /// A custom policy with two levels and `Rounding::Down` expires entries on
    /// or before their deadlines.
    #[test]
    fn custom_policy_runs_on_no_std_instant() {
        struct Short;
        impl Policy for Short {
            const SLOTS: &'static [usize] = &[32, 32];
            const RESOLUTION: &'static [u64] = &[1, 32];
            const ROUNDING: Rounding = Rounding::Down;
        }

        let start = NanosInstant::from_nanos(10_000);
        let mut wheel: TimingWheel<u32, Short, NanosInstant> = TimingWheel::starting_at(start);
        let due = start.checked_add(Duration::from_millis(50)).unwrap();
        let key = wheel.insert(due, 7);
        wheel.advance_to(due);
        let expired: alloc::vec::Vec<_> = wheel.drain_expired().collect();
        assert_eq!(expired, alloc::vec![(key, 7)]);
    }
}
