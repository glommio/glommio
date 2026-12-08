//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! OS-agnostic [`Timer`] future, [`sleep`], and [`timeout`] combinator backed
//! by [`CoreReactor`](crate::reactor::CoreReactor).

#![deny(unsafe_code)]
#![warn(missing_docs, missing_debug_implementations)]

use alloc::rc::{Rc, Weak};
use core::{
    fmt,
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use futures_lite::FutureExt;

use crate::{
    error::TimedOut,
    reactor::{AsCoreReactor, ReactorDriver},
    time::{Clock, MonotonicInstant},
    timer::TimerId,
};

type ReactorClock<R> = <<R as AsCoreReactor>::Driver as ReactorDriver>::Clock;
type ReactorInstant<R> = <ReactorClock<R> as Clock>::Instant;

/// A `#![no_std]` + `alloc` timer future bound to a reactor implementing
/// [`AsCoreReactor`].
///
/// Resolves to its configured deadline [`MonotonicInstant`] once the reactor's
/// monotonic clock reaches or passes it. A duration whose addition overflows
/// the clock's instant representation produces a timer with `deadline() == None`
/// that never fires until reset to a representable deadline.
///
/// If the owning reactor has already been dropped:
/// * polling a timer whose deadline has passed resolves to `Poll::Ready(when)`
///   using the cloned clock handle without panicking (requires
///   [`ReactorDriver::Clock`] clones to share the underlying time source);
/// * polling an unexpired or infinite timer clears stale state (dropping any
///   previously parked waker without retaining `cx.waker()`) and returns
///   `Poll::Pending`;
/// * [`Self::reset`] and [`Self::reset_at`] update [`Self::deadline`] and clear
///   any prior registration without panicking.
pub struct Timer<R: AsCoreReactor> {
    id: Option<TimerId>,
    when: Option<ReactorInstant<R>>,
    parked: Option<Waker>,
    reactor: Weak<R>,
    clock: ReactorClock<R>,
}

impl<R: AsCoreReactor> Unpin for Timer<R> {}

impl<R: AsCoreReactor> fmt::Debug for Timer<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Timer")
            .field("id", &self.id)
            .field("when", &self.when)
            .field("parked", &self.parked.is_some())
            .finish_non_exhaustive()
    }
}

impl<R: AsCoreReactor> Timer<R> {
    /// Creates a timer expiring `dur` from the reactor's current clock reading.
    pub fn new(reactor: &Rc<R>, dur: Duration) -> Self {
        let clock = reactor.core_reactor().clock().clone();
        let when = clock.now().checked_add(dur);
        Self {
            id: None,
            when,
            parked: None,
            reactor: Rc::downgrade(reactor),
            clock,
        }
    }

    /// Creates a timer expiring at the given monotonic instant `when`.
    pub fn at(reactor: &Rc<R>, when: ReactorInstant<R>) -> Self {
        Self::with_deadline(reactor, Some(when))
    }

    /// Creates a timer with an explicit optional deadline (`None` never fires
    /// until reset).
    pub fn with_deadline(reactor: &Rc<R>, when: Option<ReactorInstant<R>>) -> Self {
        let clock = reactor.core_reactor().clock().clone();
        Self {
            id: None,
            when,
            parked: None,
            reactor: Rc::downgrade(reactor),
            clock,
        }
    }

    /// Returns the configured deadline, or `None` if this timer never fires.
    #[inline]
    pub fn deadline(&self) -> Option<ReactorInstant<R>> {
        self.when
    }

    /// Resets the timer to expire `dur` from now, preserving any waiting task's
    /// waker.
    pub fn reset(&mut self, dur: Duration) {
        let now = self.clock.now();
        let dropped = self.reset_detached(Some(now), now.checked_add(dur));
        drop(dropped);
    }

    /// Resets the timer to expire at `when`, preserving any waiting task's
    /// waker.
    pub fn reset_at(&mut self, when: ReactorInstant<R>) {
        let dropped = self.reset_detached(None, Some(when));
        drop(dropped);
    }

    /// Deregisters the timer from the reactor, updates its deadline, and
    /// re-registers any waiting waker under the new deadline.
    ///
    /// Returns any previously parked waker when the reactor has already been
    /// dropped so callers holding a `RefCell` borrow can release the borrow
    /// before dropping the waker.
    pub fn reset_detached(
        &mut self,
        now: Option<ReactorInstant<R>>,
        when: Option<ReactorInstant<R>>,
    ) -> Option<Waker> {
        let waker = self.parked.take();
        let id = self.id.take();
        self.when = when;

        if id.is_none() && waker.is_none() {
            return None;
        }

        let Some(reactor) = self.reactor.upgrade() else {
            return waker;
        };
        let core = reactor.core_reactor();

        let waker = match id {
            Some(id) => {
                debug_assert!(waker.is_none());
                core.remove_timer(id).or(waker)
            }
            None => waker,
        };

        if let Some(waker) = waker {
            match self.when {
                Some(when) => {
                    self.id = Some(match now {
                        Some(now) => core.insert_timer_at(now, when, waker),
                        None => core.insert_timer(when, waker),
                    });
                }
                None => self.parked = Some(waker),
            }
        }

        None
    }

    /// Detaches any parked or registered waker without dropping it so callers
    /// holding a `RefCell` borrow can release the borrow before dropping the
    /// wakers.
    #[inline]
    pub fn deregister_detached(&mut self) -> (Option<Waker>, Option<Waker>) {
        let parked = self.parked.take();
        let registered = self
            .id
            .take()
            .and_then(|id| self.reactor.upgrade()?.core_reactor().remove_timer(id));
        (parked, registered)
    }

    /// Polls this timer, returning any removed or displaced waker for the
    /// caller to drop after releasing any surrounding `RefCell` borrow.
    #[inline]
    pub fn poll_detached(
        &mut self,
        cx: &mut Context<'_>,
    ) -> (Poll<ReactorInstant<R>>, Option<Waker>) {
        let Some(when) = self.when else {
            let replaced = if self.reactor.strong_count() > 0 {
                self.parked.replace(cx.waker().clone())
            } else {
                self.parked.take()
            };
            return (Poll::Pending, replaced);
        };
        let now = self.clock.now();
        if now >= when {
            let removed = self
                .id
                .take()
                .and_then(|id| self.reactor.upgrade()?.core_reactor().remove_timer(id));
            (Poll::Ready(when), removed)
        } else {
            let Some(reactor) = self.reactor.upgrade() else {
                self.id = None;
                return (Poll::Pending, None);
            };
            let core = reactor.core_reactor();
            if let Some(id) = self.id.take() {
                if let Some(displaced) = core.update_timer_waker(id, cx.waker()) {
                    self.id = Some(id);
                    return (Poll::Pending, displaced);
                }
            }
            self.id = Some(core.insert_timer_at(now, when, cx.waker().clone()));
            (Poll::Pending, None)
        }
    }
}

impl<R: AsCoreReactor> Drop for Timer<R> {
    #[inline]
    fn drop(&mut self) {
        let dropped = self.deregister_detached();
        drop(dropped);
    }
}

impl<R: AsCoreReactor> Future for Timer<R> {
    type Output = ReactorInstant<R>;

    #[inline]
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (poll, dropped) = self.poll_detached(cx);
        drop(dropped);
        poll
    }
}

/// Sleeps for `dur` on `reactor`.
pub async fn sleep<R: AsCoreReactor>(reactor: &Rc<R>, dur: Duration) {
    Timer::new(reactor, dur).await;
}

/// Races `future` against a deadline `dur` on `reactor`.
///
/// `future` is polled before the timer, so an immediately ready future returns
/// `Ok(output)` without constructing or arming a timer.
pub async fn timeout<R: AsCoreReactor, F, T>(
    reactor: &Rc<R>,
    dur: Duration,
    future: F,
) -> Result<T, TimedOut>
where
    F: Future<Output = T>,
{
    async move { Ok(future.await) }
        .or(async move {
            Timer::new(reactor, dur).await;
            Err(TimedOut(dur))
        })
        .await
}

/// Private white-box test helpers consumed by sibling workspace crates.
pub(crate) mod internal {
    use core::task::Waker;

    use super::{AsCoreReactor, Timer, TimerId};

    /// Returns the timer's current registration handle, if armed.
    pub fn timer_id<R: AsCoreReactor>(timer: &Timer<R>) -> Option<TimerId> {
        timer.id
    }

    /// Returns whether the timer currently holds a parked infinite-deadline
    /// waker.
    pub fn timer_has_parked<R: AsCoreReactor>(timer: &Timer<R>) -> bool {
        timer.parked.is_some()
    }

    /// Replaces the timer's parked waker in white-box drop-order tests.
    pub fn timer_set_parked<R: AsCoreReactor>(
        timer: &mut Timer<R>,
        waker: Option<Waker>,
    ) -> Option<Waker> {
        core::mem::replace(&mut timer.parked, waker)
    }
}
