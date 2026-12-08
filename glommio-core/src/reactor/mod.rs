//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! OS-agnostic `#![no_std]` + `alloc` reactor engine managing dual timing
//! wheels, timer-waker dispatch, latency-timer retry/deferral loops, and
//! idle-recheck deferral over a monomorphized [`ReactorDriver`].

#![deny(unsafe_code)]
#![warn(missing_docs, missing_debug_implementations)]

use alloc::vec::Vec;
use core::{
    cell::{Cell, RefCell},
    fmt, mem,
    task::Waker,
    time::Duration,
};

use crate::{
    time::{Clock, MonotonicInstant},
    timer::{ReactorTimers, TimerId},
};

#[cfg(test)]
mod tests;

/// Monomorphized platform driver backing [`CoreReactor`].
///
/// Implementations supply the OS or hardware event loop (`io_uring` on Linux,
/// hardware timers/interrupts on bare metal, or a deterministic simulator in
/// tests) while [`CoreReactor`] owns the dual timer wheels, timer waker
/// dispatch, latency-timer retry loop, and idle recheck deferral.
pub trait ReactorDriver {
    /// Monotonic clock used for timer placement, expiry, and wait budgets.
    ///
    /// Clones of this clock **must** observe the same underlying monotonic time
    /// source (for example a zero-sized OS/hardware clock or a shared
    /// reference-counted handle), rather than snapshotting an independent
    /// counter. [`Timer`](crate::timer::Timer) clones the clock handle at
    /// construction so post-reactor-drop polls and resets remain functional
    /// while sharing the reactor's live clock.
    type Clock: Clock + Clone;
    /// Error type returned by [`Self::poll_io`] and [`Self::wait`].
    type Error: fmt::Debug;

    /// Returns a reference to this driver's monotonic clock.
    fn clock(&self) -> &Self::Clock;

    /// Returns whether the driver signals that the current executor slice
    /// should yield.
    fn need_preempt(&self) -> bool;

    /// Reports whether a task queue slice is currently running on this
    /// reactor's owning executor and whether that slice's queue is latency
    /// sensitive (`Latency::Matters(_)`).
    ///
    /// Returning `None` indicates registration occurred outside any running
    /// slice of this reactor's executor, causing [`CoreReactor`] to classify
    /// the timer as latency-sensitive whenever any latency queue exists.
    #[inline]
    fn current_slice_is_latency_sensitive(&self) -> Option<bool> {
        None
    }

    /// Resets per-pass latency-timer state as a [`CoreReactor::react`]
    /// iteration begins.
    #[inline]
    fn begin_pass(&self) {}

    /// Performs a non-blocking I/O poll for spin-before-park loops, adding the
    /// number of woken tasks to `woke`.
    #[inline]
    fn poll_io(&self, _woke: &mut usize) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Drains driver-managed remote/cross-core wake sources (such as foreign
    /// wakes and shared channels), returning the number of tasks woken.
    #[inline]
    fn process_remote_events(&self) -> usize {
        0
    }

    /// Invokes a due timer [`Waker`].
    ///
    /// The default implementation calls [`Waker::wake`] directly without
    /// catching panics: on unwinding targets, a panicking waker will unwind out
    /// of [`CoreReactor::process_timers`] and drop the remaining wakers already
    /// drained from the wheel for that batch. Platform drivers on `std` targets
    /// (such as Linux) should override this to catch and log panics from
    /// misbehaving wakers so remaining due timers still wake.
    #[inline]
    fn wake_timer(&self, waker: Waker) {
        waker.wake();
    }

    /// Submits and reaps platform events, optionally blocking when `may_sleep`
    /// is `true` and no work has been made runnable.
    ///
    /// `woke` is the number of tasks already woken during the current pass's
    /// timer and remote-event drain. Drivers **must not** block whenever
    /// `!may_sleep`, `woke > 0`, or the driver's own pre-sleep event drain
    /// wakes any task; blocking with runnable work can stall the executor
    /// indefinitely until an unrelated external event arrives.
    ///
    /// `next_user_timer` is computed lazily only if the driver commits to
    /// sleeping. `latency_timer` provides the earliest armed latency timer's
    /// deadline and remaining duration. Returns `Ok(true)` if the driver
    /// actually parked/slept, or `Ok(false)` otherwise.
    #[allow(clippy::too_many_arguments)]
    fn wait(
        &self,
        preempt_timer: impl Fn() -> Option<Duration>,
        next_user_timer: impl FnOnce() -> Option<Duration>,
        latency_timer: Option<(<Self::Clock as Clock>::Instant, Duration)>,
        may_sleep: bool,
        recheck_throttles: bool,
        woke: usize,
    ) -> Result<bool, Self::Error>;

    /// Shortens an already-armed preempt timer to at most `latency`.
    #[inline]
    fn tighten_preempt_timer(&self, _latency: Duration) {}

    /// Hastens the driver's latency-timer wakeup so it fires no later than
    /// `deadline`.
    #[inline]
    fn hasten_latency_timer(&self, _deadline: <Self::Clock as Clock>::Instant) {}

    /// Reports whether a latency timer fired during the current pass and
    /// clears that state.
    #[inline]
    fn latency_timer_fired(&self) -> bool {
        false
    }

    /// Reports whether arming a latency timer was deferred during the current
    /// pass and clears that state.
    #[inline]
    fn take_deferred_latency_timer(&self) -> bool {
        false
    }
}

/// Access to an embedded [`CoreReactor`] from either [`CoreReactor<D>`] itself
/// or a platform wrapper (such as Linux's `Reactor`), allowing
/// [`Timer`](crate::timer::Timer) to hold a single `Weak<R>` with zero extra
/// indirection and unambiguous type inference.
///
/// Implementations must consistently return the same underlying
/// [`CoreReactor`] instance for the lifetime of `self`: [`Timer`](crate::timer::Timer)
/// resolves [`Self::core_reactor`] again on poll, reset, and drop using the
/// reactor-local [`TimerId`] minted during registration.
pub trait AsCoreReactor {
    /// Platform driver backing the embedded [`CoreReactor`].
    type Driver: ReactorDriver;

    /// Returns a reference to the underlying [`CoreReactor`].
    fn core_reactor(&self) -> &CoreReactor<Self::Driver>;
}

impl<D: ReactorDriver> AsCoreReactor for CoreReactor<D> {
    type Driver = D;

    #[inline(always)]
    fn core_reactor(&self) -> &CoreReactor<D> {
        self
    }
}

/// OS-agnostic cooperative reactor engine parameterized over `D`.
///
/// Field declaration order drops `timers` before `driver` so any remaining
/// timer wakers are released while the driver is still alive.
pub struct CoreReactor<D: ReactorDriver> {
    timers: RefCell<ReactorTimers<<D::Clock as Clock>::Instant>>,
    /// Reused across polls so expiring a batch of timers allocates nothing.
    /// Lives outside `timers` so it can be filled under that borrow and
    /// drained after it is released.
    timer_wakers: RefCell<Vec<Waker>>,
    /// Whether any `Latency::Matters` queue exists, which is what a timer
    /// registered outside a queue's slice is classed by.
    latency_queues: Cell<bool>,
    /// Whether the next non-sleeping [`Self::react`] pass immediately follows
    /// an idle wakeup (`spin_poll` or sleeping `react`), before task queues
    /// have had a turn to run and drain any arrivals that woke them.
    defer_next_react_recheck: Cell<bool>,
    driver: D,
}

impl<D: ReactorDriver> fmt::Debug for CoreReactor<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreReactor")
            .field("latency_queues", &self.latency_queues.get())
            .field(
                "defer_next_react_recheck",
                &self.defer_next_react_recheck.get(),
            )
            .finish_non_exhaustive()
    }
}

/// Deadline and remaining duration of the earliest armed latency timer.
type LatencyTimer<D> = (<<D as ReactorDriver>::Clock as Clock>::Instant, Duration);

impl<D: ReactorDriver> CoreReactor<D> {
    /// Creates a new core reactor backed by `driver`, anchoring its timer
    /// wheel at `driver.clock().now()`.
    pub fn new(driver: D) -> Self {
        let timers = ReactorTimers::new_with_clock(driver.clock());
        Self {
            timers: RefCell::new(timers),
            timer_wakers: RefCell::new(Vec::new()),
            latency_queues: Cell::new(false),
            defer_next_react_recheck: Cell::new(false),
            driver,
        }
    }

    /// Returns a reference to the underlying platform driver.
    #[inline(always)]
    pub fn driver(&self) -> &D {
        &self.driver
    }

    /// Returns a reference to the driver's monotonic clock.
    #[inline(always)]
    pub fn clock(&self) -> &D::Clock {
        self.driver.clock()
    }

    /// Returns whether the driver signals that the current slice should yield.
    #[inline(always)]
    pub fn need_preempt(&self) -> bool {
        self.driver.need_preempt()
    }

    /// Updates whether any `Latency::Matters` task queue currently exists.
    #[inline]
    pub fn inform_latency_queues(&self, exist: bool) {
        self.latency_queues.set(exist);
    }

    /// Shortens an already-armed preempt timer to at most `latency`.
    #[inline]
    pub fn tighten_preempt_timer(&self, latency: Duration) {
        self.driver.tighten_preempt_timer(latency);
    }

    /// Registers a timer expiring at `when`, returning a reactor-local handle
    /// that remains valid across wheel cascades until the timer fires or is
    /// removed.
    ///
    /// The returned [`TimerId`] is local to this [`CoreReactor`] instance and
    /// must not be passed to another reactor.
    #[inline]
    pub fn insert_timer(&self, when: <D::Clock as Clock>::Instant, waker: Waker) -> TimerId {
        self.insert_timer_inner(None, when, waker)
    }

    /// Like [`Self::insert_timer`], reusing a clock reading `now` already
    /// taken by the caller so an empty wheel catches up without an extra clock
    /// read.
    ///
    /// The returned [`TimerId`] is local to this [`CoreReactor`] instance and
    /// must not be passed to another reactor.
    #[inline]
    pub fn insert_timer_at(
        &self,
        now: <D::Clock as Clock>::Instant,
        when: <D::Clock as Clock>::Instant,
        waker: Waker,
    ) -> TimerId {
        self.insert_timer_inner(Some(now), when, waker)
    }

    #[inline]
    fn insert_timer_inner(
        &self,
        now: Option<<D::Clock as Clock>::Instant>,
        when: <D::Clock as Clock>::Instant,
        waker: Waker,
    ) -> TimerId {
        let latency = self
            .driver
            .current_slice_is_latency_sensitive()
            .unwrap_or_else(|| self.latency_queues.get());
        let id = match now {
            Some(now) => self
                .timers
                .borrow_mut()
                .insert_at(now, when, waker, latency),
            None => {
                let inserted = self
                    .timers
                    .borrow_mut()
                    .try_insert_without_clock(when, waker, latency);
                match inserted {
                    Ok(id) => id,
                    Err(waker) => {
                        let now = self.driver.clock().now();
                        self.timers
                            .borrow_mut()
                            .insert_at(now, when, waker, latency)
                    }
                }
            }
        };
        if latency {
            self.driver.hasten_latency_timer(when);
        }
        id
    }

    /// Deregisters a timer, returning its waker if it had not yet fired.
    ///
    /// `id` must have been issued by this [`CoreReactor`]; passing a handle
    /// from another reactor may match and remove an unrelated timer.
    #[inline]
    pub fn remove_timer(&self, id: TimerId) -> Option<Waker> {
        let mut timers = self.timers.borrow_mut();
        timers.remove(id)
    }

    /// Updates a registered timer's waker in place, returning `None` if `id`
    /// is no longer live or `Some(displaced)` after releasing the `timers`
    /// borrow.
    ///
    /// `id` must have been issued by this [`CoreReactor`]; passing a handle
    /// from another reactor may match and update an unrelated timer.
    ///
    /// Checks [`Waker::will_wake`] under a shared borrow and releases the
    /// borrow before cloning a replacement waker so reentrant `Waker::clone`
    /// implementations can safely access timer methods on this reactor.
    #[inline]
    pub fn update_timer_waker(&self, id: TimerId, waker: &Waker) -> Option<Option<Waker>> {
        let matches = self.timers.borrow().waker_matches(id, waker)?;
        if matches {
            return Some(None);
        }
        let cloned = waker.clone();
        let replaced = self.timers.borrow_mut().replace_waker(id, cloned);
        match replaced {
            Ok(displaced) => Some(Some(displaced)),
            Err(unused) => {
                drop(unused);
                None
            }
        }
    }

    /// Returns whether `id` still names a live registered timer.
    ///
    /// `id` must have been issued by this [`CoreReactor`]; passing a handle
    /// from another reactor may match an unrelated timer.
    #[inline]
    pub fn timer_exists(&self, id: TimerId) -> bool {
        self.timers.borrow().contains(id)
    }

    /// Wakes everything that has come due, returning how many timers fired.
    ///
    /// Reads no clock when no timers are armed.
    pub fn process_timers(&self) -> usize {
        if self.timers.borrow().is_empty() {
            return 0;
        }
        let now = self.driver.clock().now();
        self.process_timers_at(now)
    }

    /// Wakes everything that has come due as of `now`, returning how many
    /// timers fired.
    ///
    /// Wakers are collected under the `timers` borrow and invoked only after
    /// both `timers` and `timer_wakers` borrows are released so reentrant
    /// timer registration/cancellation inside wakers cannot conflict.
    fn process_timers_at(&self, now: <D::Clock as Clock>::Instant) -> usize {
        let mut scratch = mem::take(&mut *self.timer_wakers.borrow_mut());
        debug_assert!(
            scratch.is_empty(),
            "scratch is drained before it is returned"
        );

        self.timers
            .borrow_mut()
            .process_timers_at(now, &mut scratch);

        let woke = scratch.len();
        for waker in scratch.drain(..) {
            self.driver.wake_timer(waker);
        }
        let mut slot = self.timer_wakers.borrow_mut();
        if scratch.capacity() > slot.capacity() {
            *slot = scratch;
        }

        woke
    }

    /// Performs a non-blocking spin poll for I/O, due timers, and remote
    /// events without touching the preemption timer or sleeping.
    pub fn spin_poll(&self) -> Result<bool, D::Error> {
        let mut woke = 0;
        self.driver.poll_io(&mut woke)?;
        woke += self.process_timers();
        woke += self.driver.process_remote_events();
        let woke_any = woke > 0;
        self.defer_next_react_recheck.set(woke_any);
        Ok(woke_any)
    }

    /// Wakes due timers and remote events, then computes the earliest armed
    /// latency timer's deadline and remaining duration.
    ///
    /// Reads no clock when no timer is armed. When a latency timer remains
    /// armed after running wakers, reads a fresh timestamp so callback
    /// duration does not delay the armed latency timeout.
    fn process_external_events(&self) -> (Option<LatencyTimer<D>>, usize) {
        let empty = self.timers.borrow().is_empty();
        let mut woke = if empty {
            0
        } else {
            let now = self.driver.clock().now();
            self.process_timers_at(now)
        };
        woke += self.driver.process_remote_events();
        let latency = self.timers.borrow_mut().next_latency_expiry();
        let latency_timer = latency.map(|at| {
            let now = self.driver.clock().now();
            (at, at.saturating_duration_since(now))
        });
        (latency_timer, woke)
    }

    /// Computes how long remains until the next armed timer (plain or latency)
    /// expires, called lazily right before sleeping.
    fn next_user_timer(&self) -> Option<Duration> {
        let next = self.timers.borrow_mut().next_expiry()?;
        let now = self.driver.clock().now();
        Some(next.saturating_duration_since(now))
    }

    /// Drives the reactor once, optionally parking when `may_sleep` is `true`.
    ///
    /// Preserves the `window_model` contract: due timer wakers and remote
    /// events run **before** `driver.wait` drains completions or clears
    /// `need_preempt`. When a latency timer fired during `wait` or was
    /// deferred while `wait` held its ring, reruns a non-sleeping pass so the
    /// timer is woken or armed before returning while preserving `Ok(true)` if
    /// any pass parked.
    pub fn react(
        &self,
        timeout: impl Fn() -> Option<Duration>,
        mut may_sleep: bool,
    ) -> Result<bool, D::Error> {
        let started_idle = may_sleep;
        let deferred = self.defer_next_react_recheck.replace(false);
        let mut recheck_throttles = started_idle || !deferred;
        let mut slept = false;
        loop {
            self.driver.begin_pass();
            let (latency_timer, woke) = self.process_external_events();

            let parked = self.driver.wait(
                &timeout,
                || self.next_user_timer(),
                latency_timer,
                may_sleep,
                recheck_throttles,
                woke,
            )?;

            if parked {
                slept = true;
            }

            if self.driver.latency_timer_fired() || self.driver.take_deferred_latency_timer() {
                may_sleep = false;
                recheck_throttles = false;
                continue;
            }

            if parked {
                self.process_timers();
                self.driver.process_remote_events();
            }

            if started_idle {
                self.defer_next_react_recheck.set(true);
            }
            return Ok(slept);
        }
    }
}

/// Private white-box test helpers consumed by sibling workspace crates.
pub(crate) mod internal {
    use super::{Clock, CoreReactor, ReactorDriver};

    /// Returns whether the next non-sleeping `react` pass will defer throttle
    /// rechecking.
    pub fn defer_next_react_recheck<D: ReactorDriver>(reactor: &CoreReactor<D>) -> bool {
        reactor.defer_next_react_recheck.get()
    }

    /// Returns the wheel's earliest armed latency-timer deadline, if any.
    pub fn next_latency_expiry<D: ReactorDriver>(
        reactor: &CoreReactor<D>,
    ) -> Option<<D::Clock as Clock>::Instant> {
        reactor.timers.borrow_mut().next_latency_expiry()
    }
}
