//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! The reactor's view of the timer wheel.
//!
//! Thin on purpose. The wheel owns its entries and knows where each one sits,
//! so this layer holds no index of its own. An earlier version kept a
//! parallel `HashMap` from timer to deadline and answered "when is the next
//! timer" by scanning it, which made every poll cost the whole population.
//!
//! Timers registered from a `Latency::Matters` queue live in a second wheel,
//! so that the earliest of them is found as cheaply as the earliest of all.

use super::wheel::{Key, Millis, TimingWheel};
use crate::time::{Clock, MonotonicInstant};
use alloc::{boxed::Box, vec::Vec};
use core::{mem, task::Waker, time::Duration};

/// Maximum time a wheel's `current_tick` may lag behind `now` while skipping
/// `advance_to` on passes where no timer is due. Bounding the lag prevents
/// `place_at` (`deadline - current_tick`) from drifting into coarser levels or
/// the overflow map across long stretches of armed and cancelled timeouts.
const DRIFT_GUARD: Duration = Duration::from_millis(256);

/// Distance between an empty wheel's `last_advanced` and a newly inserted
/// deadline past which `insert_with_clock` reads the clock once to catch
/// `current_tick` up before placement.
const EMPTY_INSERT_CATCHUP: Duration = Duration::from_secs(60);

/// A registered timer: its handle in the wheel that holds it, and which
/// wheel that is.
///
/// Handles are local to the [`ReactorTimers`] (and [`CoreReactor`](crate::reactor::CoreReactor))
/// that issued them: passing a handle to a different timer set or reactor may
/// match and affect an unrelated timer with the same wheel-local slot and
/// generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerId {
    key: Key,
    latency: bool,
}

impl TimerId {
    /// Whether the timer is among the latency timers.
    pub fn is_latency(&self) -> bool {
        self.latency
    }
}

type Wheel<I> = TimingWheel<Waker, Millis, I>;

/// A timing wheel paired with a lazily refreshed lower bound on its earliest
/// live deadline.
///
/// Invariant: whenever [`Self::wheel`] is non-empty, [`Self::due`] is `Some(d)`
/// with `d` no later than every live entry's deadline, even while
/// [`Self::due_dirty`] is true. A removal that invalidates the tracked minimum
/// marks [`Self::due_dirty`] in O(1); callers that only need to know whether
/// anything is due now can still skip `advance_to` while `d > now`, while
/// callers that need an up-to-date next expiry refresh once lazily.
#[derive(Debug)]
struct TrackedWheel<I: MonotonicInstant> {
    wheel: Wheel<I>,
    due: Option<I>,
    due_key: Option<Key>,
    due_dirty: bool,
}

impl<I: MonotonicInstant> TrackedWheel<I> {
    fn starting_at(start: I) -> Self {
        Self {
            wheel: TimingWheel::starting_at(start),
            due: None,
            due_key: None,
            due_dirty: false,
        }
    }

    fn insert(
        &mut self,
        now: Option<I>,
        read_now: impl FnOnce() -> I,
        expires_at: I,
        waker: Waker,
    ) -> Key {
        if self.wheel.is_empty() {
            let catchup_now = match now {
                Some(now) if now > self.wheel.last_advanced() => Some(now),
                Some(_) => None,
                None if expires_at.saturating_duration_since(self.wheel.last_advanced())
                    >= EMPTY_INSERT_CATCHUP =>
                {
                    let real_now = read_now();
                    (real_now > self.wheel.last_advanced()).then_some(real_now)
                }
                None => None,
            };
            if let Some(catchup_now) = catchup_now {
                self.wheel.advance_to(catchup_now);
            }
        }

        let key = self.wheel.insert(expires_at, waker);
        if self.due.is_none_or(|due| expires_at < due) {
            self.due = Some(expires_at);
            self.due_key = Some(key);
            self.due_dirty = false;
        }
        key
    }

    fn remove(&mut self, key: Key) -> Option<Waker> {
        let removed = self.wheel.remove(key)?;
        if self.wheel.is_empty() {
            self.due = None;
            self.due_key = None;
            self.due_dirty = false;
        } else if self.due_key.is_none() || self.due_key == Some(key) {
            self.due_key = None;
            self.due_dirty = true;
        }
        Some(removed)
    }

    fn refresh_due(&mut self) {
        if self.due_dirty {
            self.due = self.wheel.next_expiry();
            self.due_key = None;
            self.due_dirty = false;
        }
    }

    fn next_expiry(&mut self) -> Option<I> {
        self.refresh_due();
        self.due
    }

    /// Advances the wheel and drains expired wakers only when an entry may be
    /// due or when `current_tick` has lagged behind `now` by [`DRIFT_GUARD`].
    fn process_at(&mut self, now: I, expired: &mut Vec<(Key, Waker)>, wakers: &mut Vec<Waker>) {
        if self.wheel.is_empty() {
            if now.saturating_duration_since(self.wheel.last_advanced()) >= DRIFT_GUARD {
                self.wheel.advance_to(now);
            }
            return;
        }
        let is_due = self.due.is_some_and(|due| due <= now);
        let drifted = now.saturating_duration_since(self.wheel.last_advanced()) >= DRIFT_GUARD;
        if is_due || drifted {
            self.wheel.advance_to(now);
            self.wheel.drain_expired_into(expired);
            if !expired.is_empty() {
                wakers.extend(expired.drain(..).map(|(_, waker)| waker));
            }
            self.due = self.wheel.next_expiry();
            self.due_key = None;
            self.due_dirty = false;
        }
    }
}

/// Dual-wheel timer storage separating latency-sensitive and plain timers.
#[derive(Debug)]
pub struct ReactorTimers<I: MonotonicInstant> {
    wheel: TrackedWheel<I>,

    /// The timers registered from `Latency::Matters` queues. Built on the
    /// first such timer: an executor without one does not pay for a second
    /// wheel's slots.
    latency: Option<Box<TrackedWheel<I>>>,

    /// Kept across polls so that draining a batch of expiries allocates
    /// nothing. Always empty between calls.
    expired: Vec<(Key, Waker)>,
}

#[cfg(feature = "std")]
impl ReactorTimers<std::time::Instant> {
    /// Creates an empty timer set anchored at [`std::time::Instant::now`].
    pub fn new() -> Self {
        Self::starting_at(std::time::Instant::now())
    }

    /// Register a timer, returning a handle that stays valid however many
    /// times the timer cascades. `latency` says the timer was registered from
    /// a `Latency::Matters` queue.
    pub fn insert(
        &mut self,
        expires_at: std::time::Instant,
        waker: Waker,
        latency: bool,
    ) -> TimerId {
        self.insert_with_clock(&crate::time::StdClock, expires_at, waker, latency)
    }
}

#[cfg(feature = "std")]
impl Default for ReactorTimers<std::time::Instant> {
    fn default() -> Self {
        Self::new()
    }
}

impl<I: MonotonicInstant> ReactorTimers<I> {
    /// Creates an empty timer set anchored at `start`.
    pub fn starting_at(start: I) -> Self {
        Self {
            wheel: TrackedWheel::starting_at(start),
            latency: None,
            expired: Vec::new(),
        }
    }

    /// Creates an empty timer set anchored at `clock.now()`.
    pub fn new_with_clock<C: Clock<Instant = I>>(clock: &C) -> Self {
        Self::starting_at(clock.now())
    }

    /// The tracked wheel that holds `id`, if it has been built.
    fn tracked_wheel_of(&mut self, id: TimerId) -> Option<&mut TrackedWheel<I>> {
        if id.latency {
            self.latency.as_deref_mut()
        } else {
            Some(&mut self.wheel)
        }
    }

    /// Register a timer using `clock` only if an empty wheel needs catchup or
    /// the latency wheel is constructed lazily.
    pub fn insert_with_clock<C: Clock<Instant = I>>(
        &mut self,
        clock: &C,
        expires_at: I,
        waker: Waker,
        latency: bool,
    ) -> TimerId {
        let tracked = if latency {
            self.latency
                .get_or_insert_with(|| Box::new(TrackedWheel::starting_at(clock.now())))
        } else {
            &mut self.wheel
        };
        TimerId {
            key: tracked.insert(None, || clock.now(), expires_at, waker),
            latency,
        }
    }

    /// Attempts to register a timer without reading a clock.
    ///
    /// Returns `Ok(id)` on the fast path, or `Err(waker)` when the wheel needs
    /// a fresh clock reading first (either to initialize the lazy latency wheel
    /// or to catch up an empty wheel whose anchor is more than
    /// `EMPTY_INSERT_CATCHUP` behind `expires_at`), allowing callers to read
    /// the clock after releasing any surrounding `RefCell` borrow.
    pub(crate) fn try_insert_without_clock(
        &mut self,
        expires_at: I,
        waker: Waker,
        latency: bool,
    ) -> Result<TimerId, Waker> {
        let tracked = if latency {
            let Some(tracked) = self.latency.as_deref_mut() else {
                return Err(waker);
            };
            tracked
        } else {
            &mut self.wheel
        };
        if tracked.wheel.is_empty()
            && expires_at.saturating_duration_since(tracked.wheel.last_advanced())
                >= EMPTY_INSERT_CATCHUP
        {
            return Err(waker);
        }
        Ok(TimerId {
            key: tracked.insert(
                None,
                || unreachable!("catchup threshold checked above"),
                expires_at,
                waker,
            ),
            latency,
        })
    }

    /// Like [`Self::insert_with_clock`], reusing a clock reading `now` already
    /// taken by the caller so an empty wheel catches up in O(1) without a
    /// second clock read.
    pub fn insert_at(&mut self, now: I, expires_at: I, waker: Waker, latency: bool) -> TimerId {
        let tracked = if latency {
            self.latency
                .get_or_insert_with(|| Box::new(TrackedWheel::starting_at(now)))
        } else {
            &mut self.wheel
        };
        TimerId {
            key: tracked.insert(Some(now), || now, expires_at, waker),
            latency,
        }
    }

    /// Withdraw a timer, handing back its waker. `None` if it has already
    /// fired.
    pub fn remove(&mut self, id: TimerId) -> Option<Waker> {
        self.tracked_wheel_of(id)?.remove(id.key)
    }

    /// Points a registered timer at `waker`.
    ///
    /// `None` when the handle no longer names a timer. Otherwise the waker it
    /// displaced, if any: none when the timer already wakes the same task,
    /// which is a re-poll from it and costs neither a clone nor a drop. The
    /// displaced waker is handed back rather than dropped here, since dropping
    /// a task's last waker can run code that reaches for these timers.
    pub fn update_waker(&mut self, id: TimerId, waker: &Waker) -> Option<Option<Waker>> {
        let current = self.tracked_wheel_of(id)?.wheel.get_mut(id.key)?;
        if current.will_wake(waker) {
            return Some(None);
        }
        Some(Some(mem::replace(current, waker.clone())))
    }

    /// Returns `None` when `id` no longer names a live timer, `Some(true)`
    /// when its stored waker already satisfies [`Waker::will_wake`], or
    /// `Some(false)` when a replacement clone is required.
    #[inline]
    pub(crate) fn waker_matches(&self, id: TimerId, waker: &Waker) -> Option<bool> {
        let wheel = if id.latency {
            &self.latency.as_deref()?.wheel
        } else {
            &self.wheel.wheel
        };
        Some(wheel.get(id.key)?.will_wake(waker))
    }

    /// Installs an already-cloned `waker` on `id`, returning `Ok(displaced)`
    /// if `id` is still live or `Err(waker)` if `id` disappeared before the
    /// swap so the caller can drop `waker` outside any surrounding borrow.
    #[inline]
    pub(crate) fn replace_waker(&mut self, id: TimerId, waker: Waker) -> Result<Waker, Waker> {
        let Some(current) = self
            .tracked_wheel_of(id)
            .and_then(|tracked| tracked.wheel.get_mut(id.key))
        else {
            return Err(waker);
        };
        Ok(mem::replace(current, waker))
    }

    /// Whether a handle still names a live timer.
    pub fn contains(&self, id: TimerId) -> bool {
        if id.latency {
            self.latency
                .as_ref()
                .is_some_and(|w| w.wheel.contains(id.key))
        } else {
            self.wheel.wheel.contains(id.key)
        }
    }

    /// Expire what is due as of `now` and append their wakers to `wakers`.
    ///
    /// Wakers are returned rather than woken here. The caller holds a
    /// `RefMut` on the reactor's timers for the duration of this call, and
    /// waking under it would let a waker that touches a timer re-enter and
    /// panic on the second borrow.
    ///
    /// The latency timers are drained first, so that of the queues woken
    /// together, a latency queue enters the run queue first.
    pub fn process_timers_at(&mut self, now: I, wakers: &mut Vec<Waker>) {
        if let Some(latency) = self.latency.as_deref_mut() {
            latency.process_at(now, &mut self.expired, wakers);
        }
        self.wheel.process_at(now, &mut self.expired, wakers);
    }

    /// A conservative wake-up time for the earliest timer registered from a
    /// `Latency::Matters` queue, or `None` when there is none.
    ///
    /// This bound is guaranteed to be at or before the earliest live latency
    /// timer's deadline, but may precede the registered deadline (for example
    /// returning a coarse wheel bucket bound after a cache refresh) and can
    /// therefore change when the cache refreshes.
    ///
    /// Recomputes lazily once after the earliest tracked latency timer is
    /// withdrawn so a cancelled deadline never pins the bound or triggers a
    /// spurious latency-ring timeout.
    pub fn next_latency_expiry(&mut self) -> Option<I> {
        self.latency
            .as_deref_mut()
            .and_then(TrackedWheel::next_expiry)
    }

    /// A conservative wake-up time for the next armed timer (plain or latency),
    /// or `None` when none are armed.
    ///
    /// Guaranteed to be at or before the earliest live deadline; may precede
    /// the registered deadline when backed by a coarse wheel bucket bound.
    ///
    /// Called lazily only when the reactor is about to sleep, so busy passes
    /// never pay for querying the plain wheel.
    pub fn next_expiry(&mut self) -> Option<I> {
        let latency = self.next_latency_expiry();
        let plain = self.wheel.next_expiry();
        match (plain, latency) {
            (Some(plain), Some(latency)) => Some(plain.min(latency)),
            (plain, latency) => plain.or(latency),
        }
    }

    /// Number of live timers across both wheels.
    pub fn len(&self) -> usize {
        self.wheel.wheel.len() + self.latency.as_ref().map_or(0, |w| w.wheel.len())
    }

    /// Whether both wheels are empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::NanosInstant;

    /// A waker that does nothing when woken.
    fn dummy_waker() -> Waker {
        Waker::noop().clone()
    }

    fn add(t: NanosInstant, d: Duration) -> NanosInstant {
        t.checked_add(d).unwrap()
    }

    fn sub(t: NanosInstant, d: Duration) -> NanosInstant {
        t.checked_sub(d).unwrap()
    }

    #[test]
    fn test_insert_and_process() {
        let start = NanosInstant::ZERO;
        let mut timers = ReactorTimers::starting_at(start);

        let _id = timers.insert_at(
            start,
            add(start, Duration::from_millis(100)),
            dummy_waker(),
            false,
        );
        assert_eq!(timers.len(), 1);

        let mut wakers = Vec::new();
        timers.process_timers_at(start, &mut wakers);
        assert_eq!(wakers.len(), 0);
        assert!(timers.next_expiry().is_some());
        assert_eq!(timers.len(), 1);

        wakers.clear();
        timers.process_timers_at(add(start, Duration::from_millis(150)), &mut wakers);
        assert_eq!(wakers.len(), 1);
        assert_eq!(timers.len(), 0);
    }

    #[test]
    fn test_remove() {
        let start = NanosInstant::ZERO;
        let mut timers = ReactorTimers::starting_at(start);

        let id = timers.insert_at(
            start,
            add(start, Duration::from_millis(100)),
            dummy_waker(),
            false,
        );
        assert_eq!(timers.len(), 1);

        assert!(timers.remove(id).is_some());
        assert_eq!(timers.len(), 0);

        assert!(timers.remove(id).is_none());
    }

    #[test]
    fn test_removing_twice_reports_the_second_as_absent() {
        let start = NanosInstant::ZERO;
        let mut timers = ReactorTimers::starting_at(start);

        let id = timers.insert_at(
            start,
            add(start, Duration::from_millis(100)),
            dummy_waker(),
            false,
        );
        assert_eq!(timers.len(), 1);

        assert!(
            timers.remove(id).is_some(),
            "the first removal withdraws it"
        );
        assert_eq!(timers.len(), 0);
        assert!(
            timers.remove(id).is_none(),
            "the second finds nothing to withdraw"
        );
    }

    #[test]
    fn test_multiple_timers() {
        let start = NanosInstant::ZERO;
        let mut timers = ReactorTimers::starting_at(start);

        let id1 = timers.insert_at(
            start,
            add(start, Duration::from_millis(100)),
            dummy_waker(),
            false,
        );
        let id2 = timers.insert_at(
            start,
            add(start, Duration::from_millis(200)),
            dummy_waker(),
            false,
        );
        let id3 = timers.insert_at(
            start,
            add(start, Duration::from_millis(300)),
            dummy_waker(),
            false,
        );

        assert_eq!(timers.len(), 3);

        assert!(timers.remove(id2).is_some());
        assert_eq!(timers.len(), 2);

        assert!(timers.remove(id2).is_none(), "already gone");
        assert!(timers.remove(id1).is_some());
        assert!(timers.remove(id3).is_some());
        assert_eq!(timers.len(), 0);
    }

    /// A waker that records `tag` in `log` when woken.
    fn logging_waker(log: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>, tag: u8) -> Waker {
        struct Logged(std::sync::Arc<std::sync::Mutex<Vec<u8>>>, u8);
        impl std::task::Wake for Logged {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.lock().unwrap().push(self.1);
            }
        }
        Waker::from(std::sync::Arc::new(Logged(log.clone(), tag)))
    }

    /// Only latency timers count toward the next latency expiry, every timer
    /// counts toward the next timer, and a handle reaches its timer in
    /// whichever wheel holds it.
    #[test]
    fn latency_timers_are_kept_apart_and_reached_through_their_handles() {
        let now = NanosInstant::ZERO;
        let mut timers = ReactorTimers::starting_at(now);
        let plain = timers.insert_at(
            now,
            add(now, Duration::from_millis(100)),
            dummy_waker(),
            false,
        );
        assert_eq!(timers.next_latency_expiry(), None);

        let later = add(now, Duration::from_millis(300));
        let latency = timers.insert_at(now, later, dummy_waker(), true);
        let expiry = timers
            .next_latency_expiry()
            .expect("a latency timer is armed");
        assert!(expiry <= later && expiry > add(now, Duration::from_millis(200)));
        assert!(
            timers.next_expiry().unwrap().saturating_duration_since(now)
                <= Duration::from_millis(100)
        );
        let last = timers.insert_at(
            now,
            add(now, Duration::from_millis(400)),
            dummy_waker(),
            true,
        );
        assert_eq!(
            timers.next_latency_expiry(),
            Some(expiry),
            "a later latency timer moved the earliest"
        );
        assert!(timers.remove(last).is_some());

        assert!(timers.contains(plain) && timers.contains(latency));
        assert!(matches!(
            timers.update_waker(latency, &dummy_waker()),
            Some(None)
        ));
        assert!(timers.remove(latency).is_some());
        assert!(!timers.contains(latency));
        assert!(timers.contains(plain), "the plain timer is untouched");
        assert_eq!(timers.next_latency_expiry(), None);
        assert!(timers.remove(plain).is_some());
        assert!(timers.is_empty());

        timers.insert_at(now, later, dummy_waker(), true);
        assert!(
            timers.next_expiry().is_some(),
            "a park must wake for a latency timer too"
        );
    }

    /// The latency wheel is advanced only when its earliest timer is due, so
    /// a timer can be registered into it long after it was last advanced,
    /// and must still be woken when due and not before.
    #[test]
    fn a_latency_timer_registered_into_an_idle_wheel_fires_when_due() {
        let base = NanosInstant::from_nanos(1_000_000);
        let mut timers = ReactorTimers::starting_at(base);
        let mut wakers = Vec::new();
        let first = timers.insert_at(base, base, dummy_waker(), true);
        timers.process_timers_at(add(base, Duration::from_millis(1)), &mut wakers);
        assert_eq!(wakers.len(), 1);
        assert!(!timers.contains(first));
        assert_eq!(timers.next_latency_expiry(), None);

        let due = add(base, Duration::from_millis(320));
        timers.insert_at(base, due, dummy_waker(), true);
        assert_eq!(timers.next_latency_expiry(), Some(due));
        wakers.clear();
        timers.process_timers_at(sub(due, Duration::from_millis(1)), &mut wakers);
        assert!(wakers.is_empty(), "woken before it was due");
        timers.process_timers_at(due, &mut wakers);
        assert_eq!(wakers.len(), 1, "not woken when due");
        assert_eq!(timers.next_latency_expiry(), None);
    }

    /// Of timers that come due together, the latency ones wake first, so a
    /// latency queue enters the run queue ahead of the others woken with it.
    #[test]
    fn latency_timers_wake_first() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let due = NanosInstant::ZERO;
        let mut timers = ReactorTimers::starting_at(due);
        timers.insert_at(due, due, logging_waker(&log, 0), false);
        timers.insert_at(due, due, logging_waker(&log, 1), true);
        timers.insert_at(due, due, logging_waker(&log, 2), false);

        let mut wakers = Vec::new();
        timers.process_timers_at(add(due, Duration::from_millis(2)), &mut wakers);
        wakers.into_iter().for_each(Waker::wake);
        assert_eq!(*log.lock().unwrap(), [1, 0, 2]);
    }

    /// Regression test: withdrawing the earliest latency timer while later
    /// latency timers remain must invalidate the cached `latency_due` bound
    /// and recompute it lazily, rather than pinning `latency_due` at the
    /// cancelled deadline until that stale instant arrives.
    #[test]
    fn cancelling_earliest_latency_timer_advances_latency_due() {
        let start = NanosInstant::ZERO;
        let mut timers = ReactorTimers::starting_at(start);

        let early_due = add(start, Duration::from_secs(30));
        let late_due = add(start, Duration::from_secs(90));

        let early = timers.insert_at(start, early_due, dummy_waker(), true);
        let late = timers.insert_at(start, late_due, dummy_waker(), true);
        assert_eq!(timers.next_latency_expiry(), Some(early_due));

        assert!(timers.remove(early).is_some());
        let refreshed = timers
            .next_latency_expiry()
            .expect("late latency timer is still armed");
        assert!(
            refreshed > early_due && refreshed <= late_due,
            "stale cancelled deadline pinned latency_due: refreshed={:?} early={:?} late={:?}",
            refreshed.saturating_duration_since(start),
            early_due.saturating_duration_since(start),
            late_due.saturating_duration_since(start),
        );

        let sooner = add(start, Duration::from_secs(5));
        let sooner_id = timers.insert_at(start, sooner, dummy_waker(), true);
        assert_eq!(timers.next_latency_expiry(), Some(sooner));
        assert!(timers.remove(late).is_some());
        assert_eq!(
            timers.next_latency_expiry(),
            Some(sooner),
            "removing a non-earliest timer must keep the tracked earliest intact"
        );
        assert!(timers.remove(sooner_id).is_some());
        assert_eq!(timers.next_latency_expiry(), None);
    }

    /// Regression/design guard: skipping `advance_to` while timers remain far
    /// in the future must still advance `current_tick` periodically (drift
    /// guard) and catch empty wheels up on insert, so hours of armed and
    /// cancelled 30 s RPC timeouts never push placements past the wheel's
    /// 18.6-hour reach into the overflow `BTreeMap`.
    #[test]
    fn drift_guard_prevents_wheel_cursor_from_falling_behind_over_hours() {
        let start = NanosInstant::ZERO;
        let mut timers = ReactorTimers::starting_at(start);
        let mut wakers = Vec::new();
        let mut now = start;

        let mut plain_live =
            timers.insert_at(now, add(now, Duration::from_secs(30)), dummy_waker(), false);
        let mut lat_live =
            timers.insert_at(now, add(now, Duration::from_secs(30)), dummy_waker(), true);

        for _ in 0..2000 {
            now = add(now, Duration::from_secs(36));
            let next_plain =
                timers.insert_at(now, add(now, Duration::from_secs(30)), dummy_waker(), false);
            let next_lat =
                timers.insert_at(now, add(now, Duration::from_secs(30)), dummy_waker(), true);
            assert!(timers.remove(plain_live).is_some());
            assert!(timers.remove(lat_live).is_some());
            plain_live = next_plain;
            lat_live = next_lat;

            timers.process_timers_at(now, &mut wakers);
            assert!(wakers.is_empty(), "future 30 s timers must not fire early");
        }

        assert!(
            now.saturating_duration_since(timers.wheel.wheel.current_time())
                <= DRIFT_GUARD + Duration::from_millis(2),
            "plain wheel drifted behind now by {:?}",
            now.saturating_duration_since(timers.wheel.wheel.current_time())
        );
        let lat_wheel = &timers.latency.as_ref().unwrap().wheel;
        assert!(
            now.saturating_duration_since(lat_wheel.current_time())
                <= DRIFT_GUARD + Duration::from_millis(2),
            "latency wheel drifted behind now by {:?}",
            now.saturating_duration_since(lat_wheel.current_time())
        );

        assert!(timers.remove(plain_live).is_some());
        assert!(timers.remove(lat_live).is_some());
        assert!(timers.is_empty());

        let later = add(now, Duration::from_secs(24 * 3600));
        let after_idle = timers.insert_at(
            later,
            add(later, Duration::from_secs(30)),
            dummy_waker(),
            false,
        );
        assert!(
            later.saturating_duration_since(timers.wheel.wheel.current_time())
                <= Duration::from_millis(2),
            "empty wheel did not catch up on insert_at"
        );
        assert!(timers.remove(after_idle).is_some());
    }

    /// Guards against refreshing the cached bound to the wheel cursor after
    /// cancelling the earliest already-expired timer, which would exceed the
    /// surviving pending timer's deadline.
    #[test]
    fn cancelling_earliest_expired_timer_keeps_bound_at_or_before_surviving_deadline() {
        let start = NanosInstant::ZERO;
        let mut timers = ReactorTimers::starting_at(start);
        let mut wakers = Vec::new();
        let now = add(start, Duration::from_millis(500));

        timers.process_timers_at(now, &mut wakers);

        let d100 = add(start, Duration::from_millis(100));
        let d200 = add(start, Duration::from_millis(200));
        let first = timers.insert_at(now, d100, dummy_waker(), false);
        let _second = timers.insert_at(now, d200, dummy_waker(), false);
        assert!(timers.remove(first).is_some());

        let next = timers
            .next_expiry()
            .expect("surviving expired timer must be reported");
        assert!(
            next <= d200,
            "refreshed bound {next:?} must not exceed surviving pending deadline {d200:?}"
        );
    }
}
