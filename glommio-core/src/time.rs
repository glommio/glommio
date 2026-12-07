//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! Monotonic clock and timestamp traits for OS-agnostic runtime components.

use core::{fmt, time::Duration};

/// A monotonic point in time usable by the timing wheel, scheduler, and core
/// reactor without requiring `std::time::Instant`.
///
/// Linux builds implement this directly for `std::time::Instant` so public
/// timer APIs remain lossless (including deadlines captured before executor
/// startup). Bare-metal backends can wrap raw hardware counter ticks (such as
/// x86 `TSC` or ARM `CNTVCT_EL0`) so [`Clock::now`] stays a single instruction
/// and deadline comparisons avoid tick-to-nanosecond scaling.
pub trait MonotonicInstant: Copy + Ord + fmt::Debug {
    /// Returns `Some(self + duration)` if the result is representable by this
    /// timestamp type, or `None` on overflow or if `duration` cannot be
    /// represented by this instant's resolution.
    ///
    /// Hardware-counter backends whose tick period is coarser than 1 ms should
    /// normally quantize representable durations within range (for example,
    /// flooring or rounding to the nearest counter tick) so intermediate
    /// offsets remain representable; callers such as the timing wheel also
    /// fall back gracefully if `None` is returned.
    fn checked_add(self, duration: Duration) -> Option<Self>;

    /// Returns `Some(self - duration)` if the result is representable by this
    /// timestamp type, or `None` on underflow.
    fn checked_sub(self, duration: Duration) -> Option<Self>;

    /// Returns the elapsed [`Duration`] from `earlier` to `self`, or `None` if
    /// `earlier` is strictly later than `self`.
    fn checked_duration_since(self, earlier: Self) -> Option<Duration>;

    /// Returns the elapsed [`Duration`] from `earlier` to `self`, or
    /// [`Duration::ZERO`] if `earlier` is later than `self`.
    #[inline]
    fn saturating_duration_since(self, earlier: Self) -> Duration {
        self.checked_duration_since(earlier)
            .unwrap_or(Duration::ZERO)
    }
}

/// A monotonic time source supplying [`Self::Instant`] readings.
pub trait Clock {
    /// The monotonic timestamp type produced by this clock.
    type Instant: MonotonicInstant;

    /// Returns the current monotonic timestamp.
    fn now(&self) -> Self::Instant;
}

/// A `no_std` monotonic timestamp counting nanoseconds since an arbitrary
/// epoch.
///
/// Suitable for deterministic simulation, `no_std` unit tests, and bare-metal
/// platforms whose timebase already reports nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct NanosInstant(u64);

impl NanosInstant {
    /// The zero timestamp at the start of the epoch.
    pub const ZERO: Self = Self(0);

    /// Creates a timestamp from a raw nanosecond count.
    #[inline]
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Returns the raw nanosecond count since the epoch.
    #[inline]
    pub const fn as_nanos(self) -> u64 {
        self.0
    }
}

impl MonotonicInstant for NanosInstant {
    #[inline]
    fn checked_add(self, duration: Duration) -> Option<Self> {
        let delta = u64::try_from(duration.as_nanos()).ok()?;
        self.0.checked_add(delta).map(Self)
    }

    #[inline]
    fn checked_sub(self, duration: Duration) -> Option<Self> {
        let delta = u64::try_from(duration.as_nanos()).ok()?;
        self.0.checked_sub(delta).map(Self)
    }

    #[inline]
    fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
        self.0.checked_sub(earlier.0).map(Duration::from_nanos)
    }
}

#[cfg(feature = "std")]
impl MonotonicInstant for std::time::Instant {
    #[inline]
    fn checked_add(self, duration: Duration) -> Option<Self> {
        std::time::Instant::checked_add(&self, duration)
    }

    #[inline]
    fn checked_sub(self, duration: Duration) -> Option<Self> {
        std::time::Instant::checked_sub(&self, duration)
    }

    #[inline]
    fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
        std::time::Instant::checked_duration_since(&self, earlier)
    }

    #[inline]
    fn saturating_duration_since(self, earlier: Self) -> Duration {
        std::time::Instant::saturating_duration_since(&self, earlier)
    }
}

/// System monotonic clock backed by [`std::time::Instant::now`].
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, Default)]
pub struct StdClock;

#[cfg(feature = "std")]
impl Clock for StdClock {
    type Instant = std::time::Instant;

    #[inline]
    fn now(&self) -> Self::Instant {
        std::time::Instant::now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nanos_instant_arithmetic_handles_boundaries() {
        let t0 = NanosInstant::from_nanos(1_000);
        let t1 = t0.checked_add(Duration::from_nanos(500)).unwrap();
        assert_eq!(t1.as_nanos(), 1_500);
        assert_eq!(
            t1.checked_duration_since(t0),
            Some(Duration::from_nanos(500))
        );
        assert_eq!(t0.checked_duration_since(t1), None);
        assert_eq!(t0.saturating_duration_since(t1), Duration::ZERO);
        assert_eq!(t1.checked_sub(Duration::from_nanos(500)), Some(t0));
        assert_eq!(t0.checked_sub(Duration::from_nanos(1_001)), None);
        assert_eq!(
            NanosInstant::from_nanos(u64::MAX).checked_add(Duration::from_nanos(1)),
            None
        );
        assert_eq!(t0.checked_add(Duration::MAX), None);
    }

    #[cfg(feature = "std")]
    #[test]
    fn std_clock_is_monotonic() {
        let clock = StdClock;
        let a = clock.now();
        let b = clock.now();
        assert!(b >= a);
        assert_eq!(a.saturating_duration_since(b), Duration::ZERO);
    }
}
