//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use crate::{reactor::Reactor, task::JoinHandle, TaskQueueHandle};
use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    rc::{Rc, Weak},
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use crate::Result;

#[derive(Debug)]
struct Inner {
    /// Handle to the registered timer. `None` until the first poll registers
    /// it, since the reactor mints the handle rather than the caller.
    ///
    /// Holding a handle is what it means to be registered. Every insert mints
    /// a new one, so a handle still held when re-registering has to be removed
    /// first, or the timer it names can no longer be reached.
    id: Option<crate::timer::TimerId>,

    /// When this timer fires, or `None` for a duration past what an
    /// `Instant` can hold, which never fires and is never registered.
    when: Option<Instant>,

    /// The waiting task's waker while `when` is `None`, so a reset to a real
    /// deadline can register it.
    parked: Option<Waker>,

    reactor: Weak<Reactor>,
}

impl Inner {
    fn new(when: Option<Instant>) -> Self {
        let reactor = crate::executor().reactor();
        Inner {
            id: None,
            when,
            parked: None,
            reactor: Rc::downgrade(&reactor),
        }
    }

    /// Deregisters the timer from the reactor, updates the deadline, and
    /// re-registers the timer with the new deadline. `None` is a deadline
    /// that never comes.
    ///
    /// Reuses `now` when the caller already read the clock so an empty wheel
    /// catches up in O(1) without a second clock read.
    ///
    /// If the reactor has already been dropped, updates `self.when`, clears
    /// any prior registration handle, and returns any previously parked waker
    /// for the caller to drop after releasing any surrounding `RefCell` borrow.
    fn reset(&mut self, now: Option<Instant>, when: Option<Instant>) -> Option<Waker> {
        let waker = self.parked.take();
        let id = self.id.take();
        self.when = when;

        if id.is_none() && waker.is_none() {
            return None;
        }

        let Some(reactor) = self.reactor.upgrade() else {
            return waker;
        };

        let waker = match id {
            Some(id) => {
                debug_assert!(waker.is_none());
                reactor.remove_timer(id).or(waker)
            }
            None => waker,
        };

        if let Some(waker) = waker {
            match self.when {
                Some(when) => {
                    self.id = Some(match now {
                        Some(now) => reactor.insert_timer_at(now, when, waker),
                        None => reactor.insert_timer(when, waker),
                    });
                }
                None => self.parked = Some(waker),
            }
        }

        None
    }

    /// Detaches any parked or registered waker without dropping it so callers
    /// that hold a `RefCell` borrow release it before dropping the waker.
    fn deregister(&mut self) -> (Option<Waker>, Option<Waker>) {
        let parked = self.parked.take();
        let registered = self
            .id
            .take()
            .and_then(|id| self.reactor.upgrade()?.remove_timer(id));
        (parked, registered)
    }

    /// Polls this timer, returning any removed or displaced waker for the
    /// caller to drop after releasing any surrounding `RefCell` borrow.
    ///
    /// If the reactor has already been dropped:
    /// * a finite deadline that has already passed (`Instant::now() >= when`)
    ///   clears any stale registration handle and resolves to
    ///   `Poll::Ready(when)`;
    /// * an unexpired finite deadline clears any stale registration handle and
    ///   returns `Poll::Pending`;
    /// * an infinite deadline (`None`) releases any previously parked waker
    ///   without retaining `cx.waker()` and returns `Poll::Pending`.
    fn poll_inner(&mut self, cx: &mut Context<'_>) -> (Poll<Instant>, Option<Waker>) {
        let Some(when) = self.when else {
            let replaced = if self.reactor.strong_count() > 0 {
                self.parked.replace(cx.waker().clone())
            } else {
                self.parked.take()
            };
            return (Poll::Pending, replaced);
        };
        let now = Instant::now();
        if now >= when {
            let removed = self
                .id
                .take()
                .and_then(|id| self.reactor.upgrade()?.remove_timer(id));
            (Poll::Ready(when), removed)
        } else {
            let Some(reactor) = self.reactor.upgrade() else {
                self.id = None;
                return (Poll::Pending, None);
            };
            if let Some(id) = self.id.take() {
                if let Some(displaced) = reactor.update_timer_waker(id, cx.waker()) {
                    self.id = Some(id);
                    return (Poll::Pending, displaced);
                }
            }
            self.id = Some(reactor.insert_timer_at(now, when, cx.waker().clone()));
            (Poll::Pending, None)
        }
    }
}

/// Shared timer future used exclusively by [`TimerActionOnce`], which needs
/// concurrent handle access for [`TimerActionOnce::rearm_in`],
/// [`TimerActionOnce::rearm_at`], and [`TimerActionOnce::destroy`].
#[derive(Debug)]
struct SharedTimer {
    inner: Rc<RefCell<Inner>>,
}

impl SharedTimer {
    fn new(when: Option<Instant>) -> Self {
        Self {
            inner: Rc::new(RefCell::new(Inner::new(when))),
        }
    }
}

impl Drop for SharedTimer {
    fn drop(&mut self) {
        let mut inner = self.inner.borrow_mut();
        let dropped = inner.deregister();
        drop(inner);
        drop(dropped);
    }
}

impl Future for SharedTimer {
    type Output = Instant;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut inner = self.inner.borrow_mut();
        let (poll, dropped) = inner.poll_inner(cx);
        drop(inner);
        drop(dropped);
        poll
    }
}

/// A timer that expires after a duration of time.
///
/// Timers are futures that output the [`Instant`] at which they fired. Awaiting it causes execution of the current
/// task to be delayed by that amount which can be undesirable in an async framework to leverage full concurrency
/// of execution.
///
/// In most situations you will want to use [`TimerActionOnce`] which is a convenience wrapper around spawning a new
/// detached task on the executor into the current task queue [crate::spawn_local_into] that does a sleep before running
/// a provided future). Detaching is important so that the future is actually scheduled immediately without needing to
/// be awaited.
///
/// If you want timeout-like semantics where a future has to complete within a given deadline, consider using
/// [crate::timer::timeout].
///
/// # Executor lifetime
///
/// A `Timer` is bound to the [`LocalExecutor`](crate::LocalExecutor) on which it
/// was created. If that executor (and its reactor) has already been dropped:
/// * polling a `Timer` whose [`deadline`](Timer::deadline) has already passed
///   (`Instant::now() >= deadline`) still resolves to `Poll::Ready(deadline)`
///   without panicking;
/// * polling a `Timer` whose deadline is still in the future or `None` returns
///   `Poll::Pending` without panicking, and the dropped reactor will never wake
///   it automatically;
/// * calling [`reset`](Timer::reset) or [`reset_at`](Timer::reset_at) updates
///   [`deadline`](Timer::deadline) and clears any prior registration or parked
///   waker without panicking.
///
/// # Examples
///
/// Sleep for 100 milliseconds:
///
/// ```
/// use glommio::{timer::Timer, LocalExecutor};
/// use std::time::Duration;
///
/// async fn sleep(dur: Duration) {
///     Timer::new(dur).await;
/// }
///
/// let ex = LocalExecutor::default();
///
/// ex.run(async {
///     sleep(Duration::from_millis(100)).await;
/// });
/// ```
/// [`TimerActionOnce`]: struct.TimerActionOnce.html
#[derive(Debug)]
pub struct Timer {
    inner: Inner,
}

impl Timer {
    /// Creates a timer that expires after the given duration of time.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::Timer, LocalExecutor};
    /// use std::time::Duration;
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     Timer::new(Duration::from_millis(100)).await;
    /// });
    /// ```
    pub fn new(dur: Duration) -> Timer {
        Self::with_deadline(Instant::now().checked_add(dur))
    }

    /// Creates a timer that expires at the given instant.
    ///
    /// An instant already in the past expires the timer at its first poll.
    /// The timer resolves to `when` itself, as [`deadline`] reports it.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::Timer, LocalExecutor};
    /// use std::time::{Duration, Instant};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let when = Instant::now() + Duration::from_millis(100);
    ///     assert_eq!(Timer::at(when).await, when);
    /// });
    /// ```
    /// [`deadline`]: Timer::deadline
    pub fn at(when: Instant) -> Timer {
        Self::with_deadline(Some(when))
    }

    fn with_deadline(when: Option<Instant>) -> Timer {
        Timer {
            inner: Inner::new(when),
        }
    }

    /// The instant this timer expires at, or `None` for a timer that never
    /// does.
    ///
    /// This is the deadline as asked for, not rounded to the resolution of
    /// the reactor's timer wheel, and it is what the timer resolves to.
    /// A duration too large for an [`Instant`] to hold, such as
    /// [`Duration::MAX`], has no deadline.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::Timer, LocalExecutor};
    /// use std::time::{Duration, Instant};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let when = Instant::now() + Duration::from_secs(1);
    ///     assert_eq!(Timer::at(when).deadline(), Some(when));
    ///     assert_eq!(Timer::new(Duration::MAX).deadline(), None);
    /// });
    /// ```
    pub fn deadline(&self) -> Option<Instant> {
        self.inner.when
    }

    /// Resets the timer to expire after the new duration of time.
    ///
    /// Note that resetting a timer is different from creating a new timer
    /// because [`reset()`][`Timer::reset()`] does not remove the waker
    /// associated with the task that is polling the timer.
    ///
    /// If the owning [`LocalExecutor`](crate::LocalExecutor) has already been
    /// dropped, this updates [`deadline`](Timer::deadline) and clears any prior
    /// registration or parked waker without panicking, though the dropped
    /// reactor can no longer wake the timer.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::Timer, LocalExecutor};
    /// use std::time::Duration;
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let mut t = Timer::new(Duration::from_secs(1));
    ///     t.reset(Duration::from_millis(100));
    ///     t.await;
    /// });
    /// ```
    pub fn reset(&mut self, dur: Duration) {
        let now = Instant::now();
        let dropped = self.inner.reset(Some(now), now.checked_add(dur));
        drop(dropped);
    }

    /// Resets the timer to expire at the given instant.
    ///
    /// Like [`reset()`][`Timer::reset()`], this keeps the waker of the task
    /// polling the timer. An instant already in the past expires the timer
    /// at its next poll.
    ///
    /// If the owning [`LocalExecutor`](crate::LocalExecutor) has already been
    /// dropped, this updates [`deadline`](Timer::deadline) and clears any prior
    /// registration or parked waker without panicking, though the dropped
    /// reactor can no longer wake the timer.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::Timer, LocalExecutor};
    /// use std::time::{Duration, Instant};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let mut t = Timer::new(Duration::from_secs(1));
    ///     let sooner = Instant::now() + Duration::from_millis(100);
    ///     t.reset_at(sooner);
    ///     assert_eq!(t.await, sooner);
    /// });
    /// ```
    pub fn reset_at(&mut self, when: Instant) {
        let dropped = self.inner.reset(None, Some(when));
        drop(dropped);
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        let dropped = self.inner.deregister();
        drop(dropped);
    }
}

impl Future for Timer {
    type Output = Instant;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (poll, dropped) = self.inner.poll_inner(cx);
        drop(dropped);
        poll
    }
}

/// The TimerActionOnce struct provides an ergonomic way to fire an action at a
/// later point in time.
///
/// In practice [`Timer`] is hard to use because it will always delay the
/// current task it is awaited on. This is rarely what one wants to exploit the
/// concurrency promises of an async framework.
///
/// The [`TimerActionOnce`] creates a timer in the background and executes an
/// action when the timer expires. It also provides a convenient way to cancel a
/// timer. This is a convenience wrapper around equivalent code like this:
///
/// ```
/// use glommio::{timer::TimerActionOnce, LocalExecutorBuilder};
/// use std::time::Duration;
///
/// let handle = LocalExecutorBuilder::default()
///     .spawn(|| async move {
///         let task = glommio::spawn_local(async move {
///             glommio::timer::sleep(Duration::from_millis(100)).await;
///             println!("Executed once")
///         });
///         task.detach().await;
///     })
///     .unwrap();
/// handle.join().unwrap();
/// ```
///
/// # Executor lifetime
///
/// If the owning [`LocalExecutor`](crate::LocalExecutor) is dropped while a
/// `TimerActionOnce` handle is still alive, its background task is shut down:
/// [`destroy`](TimerActionOnce::destroy), [`cancel`](TimerActionOnce::cancel),
/// [`rearm_in`](TimerActionOnce::rearm_in), and
/// [`rearm_at`](TimerActionOnce::rearm_at) do not panic, and
/// [`join`](TimerActionOnce::join) resolves to `None` (or `Some(value)` if the
/// action had already completed before shutdown).
///
/// [`Timer`]: struct.Timer.html
#[derive(Debug)]
pub struct TimerActionOnce<T> {
    handle: JoinHandle<T>,
    inner: Rc<RefCell<Inner>>,
    reactor: Weak<Reactor>,
}

/// The [`TimerActionRepeat`] struct provides an ergonomic way to fire a
/// repeated action at specified intervals, without having to fire new
/// [`TimerActionOnce`] events
///
/// # Executor lifetime
///
/// If the owning [`LocalExecutor`](crate::LocalExecutor) is dropped while a
/// `TimerActionRepeat` handle is still alive, its background task is shut down:
/// [`destroy`](TimerActionRepeat::destroy) and
/// [`cancel`](TimerActionRepeat::cancel) do not panic, and
/// [`join`](TimerActionRepeat::join) resolves to `None` (or `Some(())` if the
/// repeat action had already finished before shutdown).
///
/// [`TimerActionOnce`]: struct.TimerActionOnce.html
#[derive(Debug)]
pub struct TimerActionRepeat {
    handle: JoinHandle<()>,
}

impl<T: 'static> TimerActionOnce<T> {
    /// Creates a [`TimerActionOnce`] that will execute the associated future
    /// once after some time is passed
    ///
    /// # Arguments
    ///
    /// * `when` a [`Duration`] that represents when to execute the action.
    /// * `action` a Future to be executed after `when` is elapsed.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionOnce, LocalExecutorBuilder};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let action = TimerActionOnce::do_in(Duration::from_millis(100), async move {
    ///             println!("Executed once");
    ///         });
    ///         action.join().await;
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`Duration`]: https://doc.rust-lang.org/std/time/struct.Duration.html
    /// [`TimerActionOnce`]: struct.TimerActionOnce.html
    pub fn do_in(when: Duration, action: impl Future<Output = T> + 'static) -> TimerActionOnce<T> {
        Self::do_in_into(when, action, crate::executor().current_task_queue()).unwrap()
    }

    /// Creates a [`TimerActionOnce`] that will execute the associated future
    /// once after some time is passed in a specific Task Queue
    ///
    /// # Arguments
    ///
    /// * `when` a [`Duration`] that represents when to execute the action.
    /// * `action` a Future to be executed after `when` is elapsed.
    /// * `tq` the [`TaskQueueHandle`] for the TaskQueue we want.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionOnce, Latency, LocalExecutorBuilder, Shares};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let tq = glommio::executor().create_task_queue(
    ///             Shares::default(),
    ///             Latency::NotImportant,
    ///             "test",
    ///         );
    ///         let action = TimerActionOnce::do_in_into(
    ///             Duration::from_millis(100),
    ///             async move {
    ///                 println!("Executed once");
    ///             },
    ///             tq,
    ///         )
    ///         .unwrap();
    ///         action.join().await;
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`Duration`]: https://doc.rust-lang.org/std/time/struct.Duration.html
    /// [`TimerActionOnce`]: struct.TimerActionOnce.html
    /// [`TaskQueueHandle`]: ../struct.TaskQueueHandle.html
    pub fn do_in_into(
        when: Duration,
        action: impl Future<Output = T> + 'static,
        tq: TaskQueueHandle,
    ) -> Result<TimerActionOnce<T>> {
        Self::spawn_after(Instant::now().checked_add(when), action, tq)
    }

    /// Spawns `action` into `tq` behind a [`SharedTimer`] holding `when`, so
    /// the clock is read at most once and the handle can rearm or destroy it.
    fn spawn_after(
        when: Option<Instant>,
        action: impl Future<Output = T> + 'static,
        tq: TaskQueueHandle,
    ) -> Result<TimerActionOnce<T>> {
        let reactor = crate::executor().reactor();
        let timer = SharedTimer::new(when);
        let inner = timer.inner.clone();

        let task = crate::spawn_local_into(
            async move {
                timer.await;
                action.await
            },
            tq,
        )?;

        Ok(TimerActionOnce {
            handle: task.detach(),
            inner,
            reactor: Rc::downgrade(&reactor),
        })
    }

    /// Creates a [`TimerActionOnce`] that will execute the associated future
    /// once at a specific time
    ///
    /// # Arguments
    ///
    /// * `when` an [`Instant`] that represents when to execute the action.
    /// * `action` a Future to be executed at time `when`.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionOnce, LocalExecutorBuilder};
    /// use std::time::{Duration, Instant};
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let when = Instant::now()
    ///             .checked_add(Duration::from_millis(100))
    ///             .unwrap();
    ///         let action = TimerActionOnce::do_at(when, async move {
    ///             println!("Executed once");
    ///         });
    ///         action.join().await;
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`Instant`]: https://doc.rust-lang.org/std/time/struct.Instant.html
    /// [`TimerActionOnce`]: struct.TimerActionOnce.html
    pub fn do_at(when: Instant, action: impl Future<Output = T> + 'static) -> TimerActionOnce<T> {
        Self::do_at_into(when, action, crate::executor().current_task_queue()).unwrap()
    }

    /// Creates a [`TimerActionOnce`] that will execute the associated future
    /// once at a specific time in a specific Task Queue.
    ///
    /// # Arguments
    ///
    /// * `when` an [`Instant`] that represents when to execute the action.
    /// * `action` a Future to be executed at time `when`.
    /// * `tq` the [`TaskQueueHandle`] for the task queue we want.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionOnce, Latency, LocalExecutorBuilder, Shares};
    /// use std::time::{Duration, Instant};
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let tq = glommio::executor().create_task_queue(
    ///             Shares::default(),
    ///             Latency::NotImportant,
    ///             "test",
    ///         );
    ///         let when = Instant::now()
    ///             .checked_add(Duration::from_millis(100))
    ///             .unwrap();
    ///         let action = TimerActionOnce::do_at_into(
    ///             when,
    ///             async move {
    ///                 println!("Executed once");
    ///             },
    ///             tq,
    ///         )
    ///         .unwrap();
    ///         action.join().await;
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`Instant`]: https://doc.rust-lang.org/std/time/struct.Instant.html
    /// [`TimerActionOnce`]: struct.TimerActionOnce.html
    /// [`TaskQueueHandle`]: ../struct.TaskQueueHandle.html
    pub fn do_at_into(
        when: Instant,
        action: impl Future<Output = T> + 'static,
        tq: TaskQueueHandle,
    ) -> Result<TimerActionOnce<T>> {
        Self::spawn_after(Some(when), action, tq)
    }

    /// Cancel an existing [`TimerActionOnce`] and waits for it to return
    ///
    /// If you want to cancel the timer but doesn't want to .await on it,
    /// prefer [`destroy`].
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionOnce, LocalExecutorBuilder};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let action = TimerActionOnce::do_in(Duration::from_millis(100), async move {
    ///             println!("Will not execute this");
    ///         });
    ///         action.cancel().await;
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`TimerActionOnce`]: struct.TimerActionOnce.html
    /// [`destroy`]: struct.TimerActionOnce.html#method.destroy
    pub async fn cancel(self) {
        self.destroy();
        self.join().await;
    }

    /// Cancel an existing [`TimerActionOnce`], without waiting for it to return
    ///
    /// This is a non-async version of [`cancel`]. It will remove the timer if
    /// it hasn't fired already and destroy the [`TimerActionOnce`] releasing
    /// the resources associated with it, but without blocking the current
    /// task. It is still possible to [`join`] the task if needed.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionOnce, LocalExecutorBuilder};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let action = TimerActionOnce::do_in(Duration::from_millis(100), async move {
    ///             println!("Will not execute this");
    ///         });
    ///         action.destroy();
    ///         action.join().await;
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`TimerActionOnce`]: struct.TimerActionOnce.html
    /// [`cancel`]: struct.TimerActionOnce.html#method.cancel
    /// [`join`]: struct.TimerActionOnce.html#method.join
    pub fn destroy(&self) {
        let mut inner = self.inner.borrow_mut();
        let parked = inner.parked.take();
        let registered = inner
            .id
            .take()
            .and_then(|id| self.reactor.upgrade()?.remove_timer(id));
        drop(inner);
        drop((parked, registered));
        self.handle.cancel();
    }

    /// Waits for a [`TimerActionOnce`] to return
    ///
    /// Returns an [`Option`] with value None if the task was canceled and Some
    /// if the action finished successfully
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionOnce, LocalExecutorBuilder};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let action = TimerActionOnce::do_in(Duration::from_millis(100), async move {
    ///             println!("Execute this in 100ms");
    ///         });
    ///         action.join().await;
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`TimerActionOnce`]: struct.TimerActionOnce.html
    /// [`Option`]: https://doc.rust-lang.org/std/option/enum.Option.html
    pub async fn join(self) -> Option<T> {
        self.handle.await
    }

    /// Rearm a [`TimerActionOnce`], so it fires in the specified [`Duration`]
    /// from now
    ///
    /// If the owning [`LocalExecutor`](crate::LocalExecutor) has already been
    /// dropped, this updates the stored deadline without panicking; the
    /// action's task has already been shut down and will not execute.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionOnce, LocalExecutorBuilder};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let action = TimerActionOnce::do_in(Duration::from_millis(100), async move {
    ///             println!("hello");
    ///         });
    ///         action.rearm_in(Duration::from_millis(100));
    ///         action.join().await
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`TimerActionOnce`]: struct.TimerActionOnce.html
    /// [`Duration`]: https://doc.rust-lang.org/std/time/struct.Duration.html
    pub fn rearm_in(&self, dur: Duration) {
        let now = Instant::now();
        let mut inner = self.inner.borrow_mut();
        let dropped = inner.reset(Some(now), now.checked_add(dur));
        drop(inner);
        drop(dropped);
    }

    /// Rearm a [`TimerActionOnce`], so it fires at the specified [`Instant`]
    ///
    /// If the owning [`LocalExecutor`](crate::LocalExecutor) has already been
    /// dropped, this updates the stored deadline without panicking; the
    /// action's task has already been shut down and will not execute.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionOnce, LocalExecutorBuilder};
    /// use std::time::{Duration, Instant};
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let action = TimerActionOnce::do_in(Duration::from_millis(100), async move {
    ///             println!("hello");
    ///         });
    ///         action.rearm_at(Instant::now());
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`TimerActionOnce`]: struct.TimerActionOnce.html
    /// [`Instant`]: https://doc.rust-lang.org/std/time/struct.Instant.html
    pub fn rearm_at(&self, when: Instant) {
        let mut inner = self.inner.borrow_mut();
        let dropped = inner.reset(None, Some(when));
        drop(inner);
        drop(dropped);
    }
}

impl TimerActionRepeat {
    /// Creates a [`TimerActionRepeat`] that will execute the associated future
    /// repeatedly in a specific Task Queue until returns None
    ///
    /// # Arguments
    ///
    /// * `action_gen` a Future to be executed repeatedly. The Future's return
    ///   value must be `Option<Duration>`. If [`Some`], It will execute again after Duration
    ///   elapses. If `None`, it stops.
    /// * `tq` the [`TaskQueueHandle`] for the TaskQueue we want.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{timer::TimerActionRepeat, Latency, LocalExecutorBuilder, Shares};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let tq = glommio::executor().create_task_queue(
    ///             Shares::default(),
    ///             Latency::NotImportant,
    ///             "test",
    ///         );
    ///         let action = TimerActionRepeat::repeat_into(
    ///             || async move {
    ///                 println!("Execute this!");
    ///                 Some(Duration::from_millis(100))
    ///             },
    ///             tq,
    ///         )
    ///         .unwrap();
    ///         action.join().await; // this never returns
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`Duration`]: https://doc.rust-lang.org/std/time/struct.Duration.html
    /// [`TimerActionRepeat`]: struct.TimerActionRepeat.html
    /// [`TaskQueueHandle`]: ../struct.TaskQueueHandle.html
    pub fn repeat_into<G, F>(mut action_gen: G, tq: TaskQueueHandle) -> Result<TimerActionRepeat>
    where
        G: FnMut() -> F + 'static,
        F: Future<Output = Option<Duration>> + 'static,
    {
        let task = crate::spawn_local_into(
            async move {
                while let Some(period) = action_gen().await {
                    Timer::new(period).await;
                }
            },
            tq,
        )?;

        Ok(TimerActionRepeat {
            handle: task.detach(),
        })
    }

    /// Creates a [`TimerActionRepeat`] that will execute the associated future
    /// repeatedly until it returns None
    ///
    /// # Arguments
    ///
    /// * `action_gen` a Future to be executed repeatedly. The Future's return
    ///   value must be `Option<Duration>`. If [`Some`], It will execute again after Duration
    ///   elapses. If `None`, it stops.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{timer::TimerActionRepeat, LocalExecutorBuilder};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let action = TimerActionRepeat::repeat(|| async move {
    ///             println!("Execute this!");
    ///             Some(Duration::from_millis(100))
    ///         });
    ///         action.join().await; // this never returns
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`Duration`]: https://doc.rust-lang.org/std/time/struct.Duration.html
    /// [`TimerActionRepeat`]: struct.TimerActionRepeat.html
    pub fn repeat<G, F>(action_gen: G) -> TimerActionRepeat
    where
        G: FnMut() -> F + 'static,
        F: Future<Output = Option<Duration>> + 'static,
    {
        Self::repeat_into(action_gen, crate::executor().current_task_queue()).unwrap()
    }

    /// Cancel an existing [`TimerActionRepeat`] and waits for it to return
    ///
    /// If you want to cancel the timer but doesn't want to .await on it,
    /// prefer [`destroy`].
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionRepeat, LocalExecutorBuilder};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let action =
    ///             TimerActionRepeat::repeat(|| async move { Some(Duration::from_millis(100)) });
    ///         action.cancel().await;
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`TimerActionRepeat`]: struct.TimerActionRepeat.html
    /// [`destroy`]: struct.TimerActionRepeat.html#method.destroy
    pub async fn cancel(self) {
        self.destroy();
        self.join().await;
    }

    /// Cancel an existing [`TimerActionRepeat`], without waiting for it to
    /// return
    ///
    /// This is a non-async version of [`cancel`]. It destroys the
    /// [`TimerActionRepeat`] and releases the resources associated with it
    /// without blocking the current task. It is still possible to [`join`] the
    /// task if needed.
    ///
    /// A repeat action arms a fresh timer for each iteration, so there is no
    /// one registration for this to withdraw. Any timer currently armed is
    /// dropped along with the cancelled task, and its drop withdraws its
    /// registration, which happens on a later turn of the executor rather than
    /// here. [`TimerActionOnce::destroy`] does
    /// withdraw immediately, because a single action has a single timer.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionRepeat, LocalExecutorBuilder};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let action =
    ///             TimerActionRepeat::repeat(|| async move { Some(Duration::from_millis(100)) });
    ///         action.destroy();
    ///         let v = action.join().await;
    ///         assert!(v.is_none())
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`TimerActionRepeat`]: struct.TimerActionRepeat.html
    /// [`cancel`]: struct.TimerActionRepeat.html#method.cancel
    /// [`join`]: struct.TimerActionRepeat.html#method.join
    pub fn destroy(&self) {
        self.handle.cancel();
    }

    /// Waits for a [`TimerActionRepeat`] to return
    ///
    /// Returns an [`Option`] with value None if the task was canceled and
    /// Some(()) if the action finished successfully
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{timer::TimerActionRepeat, LocalExecutorBuilder};
    /// use std::time::Duration;
    ///
    /// let handle = LocalExecutorBuilder::default()
    ///     .spawn(|| async move {
    ///         let action = TimerActionRepeat::repeat(|| async move { None });
    ///         let v = action.join().await;
    ///         assert!(v.is_some())
    ///     })
    ///     .unwrap();
    /// handle.join().unwrap();
    /// ```
    /// [`TimerActionRepeat`]: struct.TimerActionRepeat.html
    /// [`Option`]: https://doc.rust-lang.org/std/option/enum.Option.html
    pub async fn join(self) -> Option<()> {
        self.handle.await.map(|_| ())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::LocalExecutorBuilder;
    use rusty_fork::rusty_fork_test;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    struct CountWakes(std::sync::atomic::AtomicUsize);

    impl futures::task::ArcWake for CountWakes {
        fn wake_by_ref(arc_self: &std::sync::Arc<Self>) {
            arc_self
                .0
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn counting_waker() -> (std::sync::Arc<CountWakes>, std::task::Waker) {
        let count = std::sync::Arc::new(CountWakes(Default::default()));
        let waker = futures::task::waker(count.clone());
        (count, waker)
    }

    #[test]
    fn repolling_an_armed_timer_keeps_its_registration() {
        test_executor!(async move {
            let mut timer = Timer::new(Duration::from_secs(10));
            let (_, waker) = counting_waker();
            let mut cx = Context::from_waker(&waker);
            assert!(Pin::new(&mut timer).poll(&mut cx).is_pending());
            let armed = timer.inner.id;
            assert!(armed.is_some());

            assert!(Pin::new(&mut timer).poll(&mut cx).is_pending());
            assert_eq!(timer.inner.id, armed);

            let (_, other) = counting_waker();
            let mut cx = Context::from_waker(&other);
            assert!(Pin::new(&mut timer).poll(&mut cx).is_pending());
            assert_eq!(timer.inner.id, armed);
        });
    }

    #[test]
    fn a_repolled_timer_wakes_the_task_that_polled_it_last() {
        test_executor!(async move {
            let mut timer = Timer::new(Duration::from_millis(5));
            let (first_count, first) = counting_waker();
            let (second_count, second) = counting_waker();
            assert!(Pin::new(&mut timer)
                .poll(&mut Context::from_waker(&first))
                .is_pending());
            assert!(Pin::new(&mut timer)
                .poll(&mut Context::from_waker(&second))
                .is_pending());

            crate::timer::sleep(Duration::from_millis(20)).await;

            use std::sync::atomic::Ordering::Relaxed;
            assert_eq!(first_count.0.load(Relaxed), 0);
            assert_eq!(second_count.0.load(Relaxed), 1);
        });
    }

    #[test]
    fn duration_max_waits_forever() {
        test_executor!(async move {
            let cpu = || -> Duration {
                nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID)
                    .unwrap()
                    .into()
            };
            let before = cpu();
            let raced = futures::future::select(
                Box::pin(crate::timer::sleep(Duration::MAX)),
                Box::pin(crate::timer::sleep(Duration::from_millis(100))),
            )
            .await;
            assert!(matches!(raced, futures::future::Either::Right(_)));
            let pending = crate::timer::timeout(Duration::MAX, async {
                crate::timer::sleep(Duration::from_millis(10)).await;
                Ok(())
            });
            pending.await.unwrap();
            let mut timer = Timer::new(Duration::MAX);
            timer.reset(Duration::MAX);
            assert!(futures::poll!(&mut timer).is_pending());
            assert!(cpu() - before < Duration::from_millis(50));
        });
    }

    #[test]
    fn rearming_a_forever_action_fires() {
        test_executor!(async move {
            let action = TimerActionOnce::do_in(Duration::MAX, async {});
            crate::timer::sleep(Duration::from_millis(10)).await;
            action.rearm_in(Duration::from_millis(10));
            crate::timer::timeout(Duration::from_secs(1), async { Ok(action.join().await) })
                .await
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn rearming_a_rearmed_forever_action_takes_the_latest_deadline() {
        test_executor!(async move {
            let action = TimerActionOnce::do_in(Duration::MAX, async {});
            crate::timer::sleep(Duration::from_millis(10)).await;
            action.rearm_in(Duration::from_secs(60));
            action.rearm_in(Duration::from_millis(10));
            crate::timer::timeout(Duration::from_secs(1), async { Ok(action.join().await) })
                .await
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn rearming_back_to_forever_deregisters_the_timer() {
        test_executor!(async move {
            let action = TimerActionOnce::do_in(Duration::MAX, async {});
            crate::timer::sleep(Duration::from_millis(10)).await;
            action.rearm_in(Duration::from_secs(60));
            let registered = action
                .inner
                .borrow()
                .id
                .expect("the rearm registered nothing");
            action.rearm_in(Duration::MAX);
            assert!(!crate::executor().reactor().timer_exists(registered));
            assert!(action.inner.borrow().id.is_none());
            action.destroy();
        });
    }

    /// An action set or rearmed for an instant keeps that instant as its
    /// deadline, past or future, rather than one rebuilt from a second read
    /// of the clock.
    #[test]
    fn an_action_at_an_instant_keeps_that_instant_as_its_deadline() {
        test_executor!(async move {
            let past = Instant::now() - Duration::from_millis(1);
            let future = Instant::now() + Duration::from_secs(60);

            let action = TimerActionOnce::do_at(future, async {});
            assert_eq!(action.inner.borrow().when, Some(future));
            action.rearm_at(past);
            assert_eq!(action.inner.borrow().when, Some(past));
            action.join().await.unwrap();

            let action = TimerActionOnce::do_at(past, async {});
            assert_eq!(action.inner.borrow().when, Some(past));
            action.rearm_at(future);
            assert_eq!(action.inner.borrow().when, Some(future));
            action.destroy();
        });
    }

    #[test]
    fn dropping_a_reset_forever_timer_deregisters_it() {
        test_executor!(async move {
            let mut timer = Timer::new(Duration::MAX);
            assert!(futures::poll!(&mut timer).is_pending());
            timer.reset(Duration::from_secs(60));
            let registered = timer.inner.id.expect("the reset registered nothing");
            assert!(crate::executor().reactor().timer_exists(registered));
            drop(timer);
            assert!(!crate::executor().reactor().timer_exists(registered));
        });
    }

    #[test]
    fn destroying_a_forever_action_releases_its_waker() {
        test_executor!(async move {
            let action = TimerActionOnce::do_in(Duration::MAX, async {});
            let deadline = Instant::now() + Duration::from_secs(10);
            while action.inner.borrow().parked.is_none() {
                assert!(
                    Instant::now() < deadline,
                    "the action's task never parked on its forever timer"
                );
                crate::executor().yield_now().await;
            }
            action.destroy();
            assert!(action.inner.borrow().parked.is_none());
            action.rearm_in(Duration::from_secs(60));
            assert!(
                action.inner.borrow().id.is_none(),
                "a rearm after destroy registered the cancelled task's waker"
            );
        });
    }

    #[test]
    fn dropping_a_forever_timer_releases_its_waker() {
        test_executor!(async move {
            let mut timer = Timer::new(Duration::MAX);
            let (count, waker) = counting_waker();
            let mut cx = Context::from_waker(&waker);
            assert!(Pin::new(&mut timer).poll(&mut cx).is_pending());
            drop(waker);
            assert_eq!(std::sync::Arc::strong_count(&count), 2);
            drop(timer);
            assert_eq!(std::sync::Arc::strong_count(&count), 1);
        });
    }

    #[test]
    fn a_timer_at_an_instant_reports_it_as_its_deadline_and_fires_with_it() {
        test_executor!(async move {
            let when = Instant::now() + Duration::from_millis(20);
            let timer = Timer::at(when);
            assert_eq!(timer.deadline(), Some(when));
            assert_eq!(timer.await, when);
            assert!(Instant::now() >= when);
        });
    }

    #[test]
    fn a_timer_at_a_past_instant_is_ready_at_its_first_poll() {
        test_executor!(async move {
            let past = Instant::now();
            let mut timer = Timer::at(past);
            assert_eq!(futures::poll!(&mut timer), Poll::Ready(past));
        });
    }

    #[test]
    fn a_timer_reports_the_deadline_its_duration_asked_for() {
        test_executor!(async move {
            let before = Instant::now();
            let mut timer = Timer::new(Duration::from_secs(60));
            let after = Instant::now();
            let deadline = timer.deadline().expect("a finite timer has a deadline");
            assert!(deadline >= before + Duration::from_secs(60));
            assert!(deadline <= after + Duration::from_secs(60));

            timer.reset(Duration::MAX);
            assert_eq!(timer.deadline(), None);
            assert_eq!(Timer::new(Duration::MAX).deadline(), None);
        });
    }

    #[test]
    fn reset_at_moves_a_registered_timer_to_the_new_instant() {
        test_executor!(async move {
            let mut timer = Timer::new(Duration::from_secs(60));
            assert!(futures::poll!(&mut timer).is_pending());
            let sooner = Instant::now() + Duration::from_millis(10);
            timer.reset_at(sooner);
            assert_eq!(timer.deadline(), Some(sooner));
            let fired = crate::timer::timeout(Duration::from_secs(10), async { Ok(timer.await) })
                .await
                .expect("the timer kept its old deadline");
            assert_eq!(fired, sooner);
            assert!(
                Instant::now() < sooner + Duration::from_secs(2),
                "the timer was woken at its old registration, not the new instant"
            );
        });
    }

    #[test]
    fn reset_at_gives_a_forever_timer_a_deadline() {
        test_executor!(async move {
            let mut timer = Timer::new(Duration::MAX);
            assert!(futures::poll!(&mut timer).is_pending());
            let soon = Instant::now() + Duration::from_millis(10);
            timer.reset_at(soon);
            let fired = crate::timer::timeout(Duration::from_secs(5), async { Ok(timer.await) })
                .await
                .expect("the parked waker was not registered at the new deadline");
            assert_eq!(fired, soon);
        });
    }

    #[test]
    fn a_repeat_action_may_mutate_the_state_of_its_generator() {
        test_executor!(async move {
            let mut runs = 0;
            let action = TimerActionRepeat::repeat(move || {
                runs += 1;
                let again = runs < 3;
                async move { again.then_some(Duration::from_millis(1)) }
            });
            crate::timer::timeout(Duration::from_secs(5), async { Ok(action.join().await) })
                .await
                .expect("the repeat action did not stop after its third run")
                .expect("the repeat action was cancelled");
        });
    }

    thread_local! {
        static HOOKED: RefCell<Option<Rc<RefCell<Inner>>>> = const { RefCell::new(None) };
        static HOOK_BORROWED: Cell<Option<bool>> = const { Cell::new(None) };
    }

    struct BorrowOnDrop;

    impl futures::task::ArcWake for BorrowOnDrop {
        fn wake_by_ref(_: &std::sync::Arc<Self>) {}
    }

    impl Drop for BorrowOnDrop {
        fn drop(&mut self) {
            let borrowed = HOOKED.with(|hooked| {
                hooked
                    .borrow()
                    .as_ref()
                    .map(|inner| inner.try_borrow_mut().is_ok())
            });
            HOOK_BORROWED.with(|cell| cell.set(borrowed));
        }
    }

    #[test]
    fn a_ready_timer_drops_its_registered_waker_outside_the_borrow() {
        test_executor!(async move {
            let mut timer = SharedTimer::new(Instant::now().checked_add(Duration::from_millis(5)));
            HOOKED.with(|hooked| *hooked.borrow_mut() = Some(timer.inner.clone()));
            let hook = futures::task::waker(std::sync::Arc::new(BorrowOnDrop));
            assert!(Pin::new(&mut timer)
                .poll(&mut Context::from_waker(&hook))
                .is_pending());
            drop(hook);
            std::thread::sleep(Duration::from_millis(10));
            assert!(futures::poll!(&mut timer).is_ready());
            HOOKED.with(|hooked| hooked.borrow_mut().take());
            assert_eq!(HOOK_BORROWED.with(Cell::get), Some(true));
        });
    }

    #[test]
    fn a_replaced_parked_waker_drops_outside_the_borrow() {
        test_executor!(async move {
            let mut timer = SharedTimer::new(None);
            HOOKED.with(|hooked| *hooked.borrow_mut() = Some(timer.inner.clone()));
            let hook = futures::task::waker(std::sync::Arc::new(BorrowOnDrop));
            let mut cx = Context::from_waker(&hook);
            assert!(Pin::new(&mut timer).poll(&mut cx).is_pending());
            drop(hook);
            assert!(futures::poll!(&mut timer).is_pending());
            HOOKED.with(|hooked| hooked.borrow_mut().take());
            assert_eq!(HOOK_BORROWED.with(Cell::get), Some(true));
        });
    }

    #[test]
    fn timeout_does_not_expire() {
        test_executor!(async move {
            let now = Instant::now();
            let res = crate::timer::timeout(Duration::from_millis(50), async move {
                Timer::new(Duration::from_millis(1)).await;
                Ok(5)
            })
            .await
            .unwrap();
            let elapsed = now.elapsed();
            assert_eq!(res, 5);
            assert!(elapsed.as_millis() >= 1);
            assert!(elapsed.as_millis() < 50, "{}", elapsed.as_millis());
        });
    }

    #[test]
    fn timeout_expires() {
        test_executor!(async move {
            let now = Instant::now();
            let dur = Duration::from_millis(10);
            let err = crate::timer::timeout(dur, async move {
                Timer::new(Duration::from_millis(100)).await;
                Ok(5)
            })
            .await
            .unwrap_err();
            assert!(now.elapsed().as_millis() >= 10);
            assert!(now.elapsed().as_millis() < 100);
            assert_eq!(format!("{err}"), "Operation timed out after 10ms");
            match err {
                crate::GlommioError::TimedOut(d) => assert_eq!(d, dur),
                _ => unreachable!(),
            }
        });
    }

    #[test]
    fn timeout_expiration_cancels_future() {
        test_executor!(async move {
            struct Foo {
                val: Rc<Cell<usize>>,
            }

            impl Drop for Foo {
                fn drop(&mut self) {
                    self.val.set(10);
                }
            }

            let tracker = Rc::new(Cell::new(0));
            let f = Foo {
                val: tracker.clone(),
            };
            let dur = Duration::from_millis(10);
            let _err = crate::timer::timeout(dur, async move {
                Timer::new(Duration::from_millis(100)).await;
                f.val.set(2);
                Ok(5)
            })
            .await
            .unwrap_err();
            assert_eq!(tracker.get(), 10);
        });
    }

    #[test]
    fn basic_timer_works() {
        test_executor!(async move {
            let now = Instant::now();
            Timer::new(Duration::from_millis(100)).await;
            assert!(now.elapsed().as_millis() >= 100)
        });
    }

    #[test]
    fn basic_timer_action_instant_works() {
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(async move {
            let when = Instant::now()
                .checked_add(Duration::from_millis(50))
                .unwrap();
            let _ = TimerActionOnce::do_at(when, async move {
                *(exec1.borrow_mut()) = 1;
            });

            Timer::new(Duration::from_millis(100)).await;
            assert_eq!(*(exec2.borrow()), 1);
        });
    }

    #[test]
    fn basic_timer_action_instant_past_works() {
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(async move {
            let when = Instant::now()
                .checked_sub(Duration::from_millis(50))
                .unwrap();
            let _ = TimerActionOnce::do_at(when, async move {
                *(exec1.borrow_mut()) = 1;
            });

            crate::executor().yield_task_queue_now().await;
            assert_eq!(*(exec2.borrow()), 1);
        });
    }

    #[test]
    fn basic_timer_action_works() {
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(async move {
            let _ = TimerActionOnce::do_in(Duration::from_millis(50), async move {
                *(exec1.borrow_mut()) = 1;
            });

            Timer::new(Duration::from_millis(100)).await;
            assert_eq!(*(exec2.borrow()), 1);
        });
    }

    #[test]
    fn basic_timer_rearm_pending_timer_for_the_past_ok() {
        test_executor!(async move {
            let now = Instant::now();
            let action: TimerActionOnce<usize> =
                TimerActionOnce::do_in(Duration::from_millis(50), async move {
                    Timer::new(Duration::from_millis(50)).await;
                    1
                });

            Timer::new(Duration::from_millis(60)).await;
            action.rearm_at(Instant::now().checked_sub(Duration::from_secs(1)).unwrap());
            let ret = action.join().await;
            assert_eq!(ret.unwrap(), 1);
            assert!(now.elapsed().as_millis() >= 100);
        });
    }

    #[test]
    fn basic_timer_rearm_executed_action_ok() {
        test_executor!(async move {
            let action: TimerActionOnce<usize> =
                TimerActionOnce::do_in(Duration::from_millis(1), async move { 1 });

            Timer::new(Duration::from_millis(10)).await;
            action.rearm_at(
                Instant::now()
                    .checked_add(Duration::from_secs(100))
                    .unwrap(),
            );
            let now = Instant::now();
            let ret = action.join().await;
            assert_eq!(ret.unwrap(), 1);
            assert!(now.elapsed().as_millis() <= 10);
        });
    }

    #[test]
    fn basic_timer_rearm_future_timer_ok() {
        test_executor!(async move {
            let now = Instant::now();
            let action: TimerActionOnce<usize> =
                TimerActionOnce::do_in(Duration::from_millis(10), async move { 1 });

            action.rearm_in(Duration::from_millis(100));
            let ret = action.join().await;
            assert_eq!(ret.unwrap(), 1);
            assert!(now.elapsed().as_millis() >= 100);
        });
    }

    #[test]
    fn basic_timer_action_return_ok() {
        test_executor!(async move {
            let now = Instant::now();
            let action: TimerActionOnce<usize> =
                TimerActionOnce::do_in(Duration::from_millis(50), async move { 1 });

            let ret = action.join().await;
            assert_eq!(ret.unwrap(), 1);
            assert!(now.elapsed().as_millis() >= 50);
        });
    }

    #[test]
    fn basic_timer_action_join_reflects_cancel() {
        test_executor!(async move {
            let now = Instant::now();
            let action: TimerActionOnce<usize> =
                TimerActionOnce::do_in(Duration::from_millis(50), async move { 1 });

            action.destroy();
            let ret = action.join().await;
            assert!(ret.is_none());
            assert!(now.elapsed().as_millis() < 50);
        });
    }

    #[test]
    /// Force this to go into the task queue to make the test more realistic.
    fn basic_timer_action_cancel_works() {
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(async move {
            let action = TimerActionOnce::do_in(Duration::from_millis(50), async move {
                *(exec1.borrow_mut()) = 1;
            });
            crate::executor().yield_task_queue_now().await;
            action.cancel().await;

            Timer::new(Duration::from_millis(100)).await;
            assert_eq!(*(exec2.borrow()), 0);
        });
    }

    #[test]
    fn basic_timer_action_destroy_works() {
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(async move {
            let action = TimerActionOnce::do_in(Duration::from_millis(50), async move {
                *(exec1.borrow_mut()) = 1;
            });
            action.destroy();

            Timer::new(Duration::from_millis(100)).await;
            assert_eq!(*(exec2.borrow()), 0);
            action.join().await;
        });
    }

    #[test]
    /// Tests that if we had already started the action, it will run to
    /// completion: it did start, but should not have finished.
    fn basic_timer_action_destroy_cancel_initiated_action() {
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(async move {
            let action = TimerActionOnce::do_in(Duration::from_millis(10), async move {
                *(exec1.borrow_mut()) = 1;
                for _ in 0..10 {
                    Timer::new(Duration::from_millis(10)).await;
                    *(exec1.borrow_mut()) += 1;
                }
            });
            Timer::new(Duration::from_millis(50)).await;
            action.destroy();

            action.join().await;
            assert!(*(exec2.borrow()) > 1);
            assert_ne!(*(exec2.borrow()), 11);
        });
    }

    #[test]
    /// Tests that a detached spawn inside the action survives `destroy()`.
    /// If we had already started the action, it will run to completion.
    ///
    /// TODO(issue#540): waiting 200ms instead of the ideal 60ms
    /// (10 + 10*10 - 50) because the shorter wait does not pass in an ARM
    /// VM; it might be worth looking into the root cause and a fix.
    fn basic_timer_action_destroy_detached_spawn_survives() {
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(async move {
            let action = TimerActionOnce::do_in(Duration::from_millis(10), async move {
                crate::spawn_local(async move {
                    *(exec1.borrow_mut()) = 1;
                    for _ in 0..10 {
                        Timer::new(Duration::from_millis(10)).await;
                        *(exec1.borrow_mut()) += 1;
                    }
                })
                .detach();
            });

            Timer::new(Duration::from_millis(50)).await;
            action.destroy();
            action.join().await;
            assert_ne!(
                *(exec2.borrow()),
                11,
                "when action completes we are halfway through the count"
            );

            Timer::new(Duration::from_millis(200)).await;

            assert_eq!(
                *(exec2.borrow()),
                11,
                "because it is detached it completes the count"
            );
        });
    }

    #[test]
    /// Force this to go into the task queue to make the test more realistic;
    /// the action firing is then "too late" to cancel.
    fn basic_timer_action_cancel_fails_if_fired() {
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(async move {
            let action = TimerActionOnce::do_in(Duration::from_millis(1), async move {
                *(exec1.borrow_mut()) = 1;
            });
            Timer::new(Duration::from_millis(10)).await;
            action.cancel().await;

            Timer::new(Duration::from_millis(90)).await;
            assert_eq!(*(exec2.borrow()), 1);
        });
    }

    #[test]
    fn basic_timer_action_repeat_works() {
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(async move {
            let now = Instant::now();
            let repeat = TimerActionRepeat::repeat(move || {
                let ex = exec1.clone();
                async move {
                    *(ex.borrow_mut()) += 1;
                    if (*ex.borrow()) == 10 {
                        None
                    } else {
                        Some(Duration::from_millis(5))
                    }
                }
            });
            let v = repeat.join().await;
            assert!(v.is_some());
            assert!(now.elapsed() >= Duration::from_millis(45));
            let value = *(exec2.borrow());
            assert_eq!(value, 10);
        });
    }

    #[test]
    fn basic_timer_action_repeat_cancellation_works() {
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(async move {
            let action = TimerActionRepeat::repeat(move || {
                let ex = exec1.clone();
                async move {
                    *(ex.borrow_mut()) += 1;
                    Some(Duration::from_millis(10))
                }
            });
            Timer::new(Duration::from_millis(50)).await;
            action.cancel().await;
            let old_value = *(exec2.borrow());
            Timer::new(Duration::from_millis(50)).await;
            assert_eq!(*(exec2.borrow()), old_value);
        });
    }

    #[test]
    fn basic_timer_action_repeat_destruction_works() {
        test_executor!(async move {
            let action =
                TimerActionRepeat::repeat(move || async move { Some(Duration::from_millis(10)) });
            action.destroy();
            let v = action.join().await;
            assert!(v.is_none());
        });
    }

    #[test]
    /// There are two targets of this test:
    ///
    /// 1. To detect absence of memory leaks in case of unfinished timers.
    ///    Right now we need to run tests with ASAN. There is a crate
    ///    <https://github.com/lynnux/leak-detect-allocator> which provides
    ///    allocator with memory leak detection but it can not be used
    ///    because it works only with nightly builds.
    /// 2. Ensure correct clean up of resources in case of presence of
    ///    unfinished tasks. Previous versions of timer and executor caused
    ///    abort of the program at some cases.
    fn test_memory_leak_unfinished_timer() {
        let handle = LocalExecutorBuilder::default()
            .spawn(|| async move {
                let action = TimerActionOnce::do_in(Duration::from_millis(100), async move {
                    println!("hello");
                });

                action.rearm_in(Duration::from_millis(100));
            })
            .unwrap();

        handle.join().unwrap();
    }

    /// Whether this process may issue private expedited `membarrier`
    /// commands, which the kernel refuses until the process registers, or
    /// `None` where the kernel does not offer them.
    fn membarrier_registered() -> Option<bool> {
        const QUERY: libc::c_int = 0;
        const PRIVATE_EXPEDITED: libc::c_int = 1 << 3;
        const REGISTER_PRIVATE_EXPEDITED: libc::c_int = 1 << 4;
        let wanted = (PRIVATE_EXPEDITED | REGISTER_PRIVATE_EXPEDITED) as libc::c_long;
        let offered = unsafe { libc::syscall(libc::SYS_membarrier, QUERY, 0) };
        if offered < 0 || offered & wanted != wanted {
            return None;
        }
        Some(unsafe { libc::syscall(libc::SYS_membarrier, PRIVATE_EXPEDITED, 0) } == 0)
    }

    rusty_fork_test! {
        /// The first timer of a process sleeps for its duration, and neither
        /// `early_init()`, building the executor, nor parking on a timer
        /// registers `MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED` (eliminating
        /// the 30-80ms startup IPI and per-park `sys_membarrier` IPIs).
        ///
        /// Forked, because membarrier registration is per process and any
        /// earlier code in the test binary would pollute the probe.
        #[test]
        fn first_timer_finishes_with_expected_duration() {
            let before = membarrier_registered();
            assert_ne!(
                before,
                Some(true),
                "a fresh process is registered already, so this cannot see who registers it"
            );
            crate::early_init();
            let local_ex = LocalExecutorBuilder::new(crate::Placement::Unbound)
                .make()
                .unwrap();
            local_ex.run(async {
                let start = Instant::now();
                Timer::new(Duration::from_millis(3)).await;
                let elapsed = start.elapsed();
                assert!(
                    elapsed >= Duration::from_millis(3),
                    "Timer expired too soon: {elapsed:?}"
                );
            });
            assert_ne!(
                membarrier_registered(),
                Some(true),
                "glommio must not register private expedited membarrier"
            );
        }
    }

    /// Stage 2 probe #4: verifies `Timer` stores `Inner` inline with no
    /// `Rc<RefCell<_>>` heap indirection, and that arming and cancelling 1000
    /// concurrent 30 s RPC timers across reactor passes on both plain and
    /// `Latency::Matters` queues triggers zero `main_ring` `io_uring_enter`
    /// syscalls and arms zero `latency_timer_src` timeouts.
    #[test]
    fn concurrent_30s_rpc_timers_are_inline_and_avoid_main_ring_and_latency_timer_syscalls() {
        assert_eq!(
            std::mem::size_of::<Timer>(),
            std::mem::size_of::<Inner>(),
            "Timer must store Inner inline without Rc<RefCell<_>> indirection"
        );
        assert!(
            std::mem::size_of::<Timer>() <= 64,
            "inline Timer grew unexpectedly large: {} bytes",
            std::mem::size_of::<Timer>()
        );

        let ex = LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        ex.run(async {
            let latency_tq = crate::executor().create_task_queue(
                crate::Shares::default(),
                crate::Latency::Matters(Duration::from_millis(10)),
                "rpc_latency",
            );
            crate::executor()
                .reactor()
                .react(|| Some(Duration::from_millis(10)), false)
                .unwrap();

            for tq in [crate::executor().current_task_queue(), latency_tq] {
                crate::spawn_local_into(
                    async move {
                        let reactor = crate::executor().reactor();
                        let waker = Waker::noop().clone();
                        let mut cx = Context::from_waker(&waker);

                        let mut timers: Vec<Timer> = (0..1000)
                            .map(|_| Timer::new(Duration::from_secs(30)))
                            .collect();
                        for t in &mut timers {
                            assert!(Pin::new(t).poll(&mut cx).is_pending());
                        }
                        reactor
                            .react(|| Some(Duration::from_millis(10)), false)
                            .unwrap();

                        let enters_before = reactor.sys.main_ring_enter_count();
                        for _ in 0..8 {
                            for timer in timers.iter_mut().take(100) {
                                *timer = Timer::new(Duration::from_secs(30));
                                assert!(Pin::new(timer).poll(&mut cx).is_pending());
                            }
                            reactor
                                .react(|| Some(Duration::from_millis(10)), false)
                                .unwrap();
                            assert!(
                                !reactor.sys.has_armed_latency_timer(),
                                "30 s RPC timers must not arm a latency-ring timeout"
                            );
                        }
                        let enters_after = reactor.sys.main_ring_enter_count();
                        assert_eq!(
                            enters_after, enters_before,
                            "expected zero main_ring io_uring_enter syscalls across RPC timer churn"
                        );
                        drop(timers);
                    },
                    tq,
                )
                .unwrap()
                .await;
            }
        });
    }

    /// Regression test: polling an unexpired `Timer` (either unpolled or
    /// previously registered) after its `LocalExecutor` has been dropped must
    /// return `Poll::Pending` without panicking or self-waking, including when
    /// another `LocalExecutor` is later running on the same thread.
    #[test]
    fn polling_an_unexpired_timer_after_executor_drop_stays_pending_without_panicking() {
        let ex = LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        let (mut unpolled, mut armed) = ex.run(async {
            let unpolled = Timer::new(Duration::from_secs(60));
            let mut armed = Timer::new(Duration::from_secs(60));
            let (_, waker) = counting_waker();
            assert!(Pin::new(&mut armed)
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
            assert!(armed.inner.id.is_some());
            (unpolled, armed)
        });
        drop(ex);

        let (count, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut unpolled).poll(&mut cx).is_pending());
        assert!(unpolled.inner.id.is_none());
        assert!(Pin::new(&mut armed).poll(&mut cx).is_pending());
        assert!(armed.inner.id.is_none());
        assert_eq!(count.0.load(std::sync::atomic::Ordering::Relaxed), 0);

        let ex2 = LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        ex2.run(async move {
            assert!(Pin::new(&mut armed).poll(&mut cx).is_pending());
            assert!(armed.inner.id.is_none());
        });
        assert_eq!(count.0.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// Regression test: polling a previously registered `Timer` whose deadline
    /// has already passed after its `LocalExecutor` has been dropped must
    /// resolve to `Poll::Ready(deadline)` without panicking, matching an
    /// unpolled expired timer.
    #[test]
    fn polling_an_expired_armed_timer_after_executor_drop_resolves_to_deadline() {
        let ex = LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        let (mut armed, when, mut unpolled_past, past) = ex.run(async {
            let when = Instant::now() + Duration::from_millis(5);
            let mut armed = Timer::at(when);
            let (_, waker) = counting_waker();
            assert!(Pin::new(&mut armed)
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
            assert!(armed.inner.id.is_some());
            let past = Instant::now() - Duration::from_millis(5);
            let unpolled_past = Timer::at(past);
            (armed, when, unpolled_past, past)
        });
        drop(ex);

        while Instant::now() < when {
            std::thread::sleep(Duration::from_millis(1));
        }

        let (_, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        assert_eq!(Pin::new(&mut armed).poll(&mut cx), Poll::Ready(when));
        assert!(armed.inner.id.is_none());
        assert_eq!(
            Pin::new(&mut unpolled_past).poll(&mut cx),
            Poll::Ready(past)
        );
    }

    /// Regression test: calling `reset` or `reset_at` on a previously
    /// registered `Timer` after its `LocalExecutor` has been dropped must
    /// clear the stale registration and update the deadline without panicking.
    #[test]
    fn resetting_an_armed_timer_after_executor_drop_updates_deadline_without_panicking() {
        let ex = LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        let (mut to_future, mut to_past, mut to_forever) = ex.run(async {
            let (_, waker) = counting_waker();
            let mut cx = Context::from_waker(&waker);
            let mut arm = || {
                let mut t = Timer::new(Duration::from_secs(60));
                assert!(Pin::new(&mut t).poll(&mut cx).is_pending());
                assert!(t.inner.id.is_some());
                t
            };
            (arm(), arm(), arm())
        });
        drop(ex);

        let (_, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);

        let before = Instant::now();
        to_future.reset(Duration::from_secs(30));
        assert!(to_future.inner.id.is_none());
        assert!(to_future
            .deadline()
            .is_some_and(|d| d >= before + Duration::from_secs(30)));
        assert!(Pin::new(&mut to_future).poll(&mut cx).is_pending());

        let past = Instant::now() - Duration::from_secs(1);
        to_past.reset_at(past);
        assert!(to_past.inner.id.is_none());
        assert_eq!(to_past.deadline(), Some(past));
        assert_eq!(Pin::new(&mut to_past).poll(&mut cx), Poll::Ready(past));

        to_forever.reset(Duration::MAX);
        assert!(to_forever.inner.id.is_none());
        assert_eq!(to_forever.deadline(), None);
        assert!(Pin::new(&mut to_forever).poll(&mut cx).is_pending());
    }

    /// Regression test: resetting a parked `Duration::MAX` `Timer` after its
    /// `LocalExecutor` has been dropped must update its deadline and release
    /// the parked waker without panicking.
    #[test]
    fn resetting_a_parked_forever_timer_after_executor_drop_releases_waker_without_panicking() {
        let ex = LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        let (mut to_future, count_future, mut to_past, count_past, mut to_forever, count_forever) =
            ex.run(async {
                let park = || {
                    let mut t = Timer::new(Duration::MAX);
                    let (count, waker) = counting_waker();
                    assert!(Pin::new(&mut t)
                        .poll(&mut Context::from_waker(&waker))
                        .is_pending());
                    drop(waker);
                    assert_eq!(std::sync::Arc::strong_count(&count), 2);
                    assert!(t.inner.parked.is_some());
                    (t, count)
                };
                let (t1, c1) = park();
                let (t2, c2) = park();
                let (t3, c3) = park();
                (t1, c1, t2, c2, t3, c3)
            });
        drop(ex);

        to_future.reset(Duration::from_secs(30));
        assert!(to_future.inner.id.is_none());
        assert!(to_future.inner.parked.is_none());
        assert!(to_future.deadline().is_some());
        assert_eq!(std::sync::Arc::strong_count(&count_future), 1);

        let past = Instant::now() - Duration::from_secs(1);
        to_past.reset_at(past);
        assert!(to_past.inner.id.is_none());
        assert!(to_past.inner.parked.is_none());
        assert_eq!(to_past.deadline(), Some(past));
        assert_eq!(std::sync::Arc::strong_count(&count_past), 1);
        let (_, waker) = counting_waker();
        assert_eq!(
            Pin::new(&mut to_past).poll(&mut Context::from_waker(&waker)),
            Poll::Ready(past)
        );

        to_forever.reset(Duration::MAX);
        assert!(to_forever.inner.id.is_none());
        assert!(to_forever.inner.parked.is_none());
        assert_eq!(to_forever.deadline(), None);
        assert_eq!(std::sync::Arc::strong_count(&count_forever), 1);
    }

    /// Polling a `Duration::MAX` `Timer` after its `LocalExecutor` has been
    /// dropped stays pending, releases any stale parked waker, and does not
    /// retain the new waker.
    #[test]
    fn polling_a_parked_forever_timer_after_executor_drop_releases_waker_and_stays_pending() {
        let ex = LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        let (mut timer, old_count) = ex.run(async {
            let mut t = Timer::new(Duration::MAX);
            let (count, waker) = counting_waker();
            assert!(Pin::new(&mut t)
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
            drop(waker);
            assert_eq!(std::sync::Arc::strong_count(&count), 2);
            (t, count)
        });
        drop(ex);

        let (new_count, new_waker) = counting_waker();
        assert!(Pin::new(&mut timer)
            .poll(&mut Context::from_waker(&new_waker))
            .is_pending());
        drop(new_waker);
        assert!(timer.inner.parked.is_none());
        assert_eq!(std::sync::Arc::strong_count(&old_count), 1);
        assert_eq!(std::sync::Arc::strong_count(&new_count), 1);
    }

    /// Regression test: `SharedTimer::poll`, `TimerActionOnce::rearm_in`, and
    /// `TimerActionOnce::rearm_at` must drop any displaced parked waker outside
    /// their `RefCell` borrow after the executor has been dropped.
    #[test]
    fn shared_timer_and_rearm_drop_parked_waker_outside_borrow_after_executor_drop() {
        let ex = LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        let (mut shared, action) = ex.run(async {
            let mut shared = SharedTimer::new(None);
            let hook = futures::task::waker(std::sync::Arc::new(BorrowOnDrop));
            assert!(Pin::new(&mut shared)
                .poll(&mut Context::from_waker(&hook))
                .is_pending());
            drop(hook);
            let action = TimerActionOnce::do_in(Duration::MAX, async {});
            (shared, action)
        });
        drop(ex);

        HOOK_BORROWED.with(|cell| cell.set(None));
        HOOKED.with(|hooked| *hooked.borrow_mut() = Some(shared.inner.clone()));
        let (_, waker) = counting_waker();
        assert!(Pin::new(&mut shared)
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        HOOKED.with(|hooked| hooked.borrow_mut().take());
        assert_eq!(HOOK_BORROWED.with(Cell::get), Some(true));
        assert!(shared.inner.borrow().parked.is_none());

        HOOK_BORROWED.with(|cell| cell.set(None));
        HOOKED.with(|hooked| *hooked.borrow_mut() = Some(action.inner.clone()));
        action.inner.borrow_mut().parked =
            Some(futures::task::waker(std::sync::Arc::new(BorrowOnDrop)));
        action.rearm_in(Duration::from_secs(10));
        HOOKED.with(|hooked| hooked.borrow_mut().take());
        assert_eq!(HOOK_BORROWED.with(Cell::get), Some(true));
        assert!(action.inner.borrow().parked.is_none());

        HOOK_BORROWED.with(|cell| cell.set(None));
        HOOKED.with(|hooked| *hooked.borrow_mut() = Some(action.inner.clone()));
        action.inner.borrow_mut().parked =
            Some(futures::task::waker(std::sync::Arc::new(BorrowOnDrop)));
        let when = Instant::now() + Duration::from_secs(5);
        action.rearm_at(when);
        HOOKED.with(|hooked| hooked.borrow_mut().take());
        assert_eq!(HOOK_BORROWED.with(Cell::get), Some(true));
        assert!(action.inner.borrow().parked.is_none());
        assert_eq!(action.inner.borrow().when, Some(when));
    }

    /// Design guard verifying consistent panic-free behavior across
    /// `TimerActionOnce` and `TimerActionRepeat` handles stored past their
    /// `LocalExecutor`'s drop.
    #[test]
    fn timer_action_once_and_repeat_operations_after_executor_drop_do_not_panic() {
        let ex = LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        let (
            pending_once,
            forever_once,
            completed_once,
            cancel_once,
            active_repeat,
            completed_repeat,
            cancel_repeat,
        ) = ex.run(async {
            let pending_once = TimerActionOnce::do_in(Duration::from_secs(60), async { 1usize });
            let forever_once = TimerActionOnce::do_in(Duration::MAX, async { 2usize });
            let completed_once = TimerActionOnce::do_in(Duration::ZERO, async { 3usize });
            let cancel_once = TimerActionOnce::do_in(Duration::from_secs(60), async { 4usize });
            let active_repeat =
                TimerActionRepeat::repeat(|| async { Some(Duration::from_secs(60)) });
            let completed_repeat = TimerActionRepeat::repeat(|| async { None });
            let cancel_repeat =
                TimerActionRepeat::repeat(|| async { Some(Duration::from_secs(60)) });

            let deadline = Instant::now() + Duration::from_secs(10);
            while pending_once.inner.borrow().id.is_none()
                || forever_once.inner.borrow().parked.is_none()
                || !completed_once.handle.is_finished()
                || !completed_repeat.handle.is_finished()
            {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for timer actions to reach initial states"
                );
                crate::executor().yield_now().await;
            }

            (
                pending_once,
                forever_once,
                completed_once,
                cancel_once,
                active_repeat,
                completed_repeat,
                cancel_repeat,
            )
        });
        drop(ex);

        let (_, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);

        let past = Instant::now() - Duration::from_secs(1);
        pending_once.rearm_in(Duration::from_secs(5));
        pending_once.rearm_at(past);
        assert_eq!(pending_once.inner.borrow().when, Some(past));
        pending_once.destroy();
        let mut join = Box::pin(pending_once.join());
        assert_eq!(join.as_mut().poll(&mut cx), Poll::Ready(None));

        forever_once.rearm_in(Duration::from_secs(5));
        forever_once.destroy();
        let mut join = Box::pin(forever_once.join());
        assert_eq!(join.as_mut().poll(&mut cx), Poll::Ready(None));

        completed_once.rearm_in(Duration::from_secs(5));
        completed_once.destroy();
        let mut join = Box::pin(completed_once.join());
        assert_eq!(join.as_mut().poll(&mut cx), Poll::Ready(Some(3)));

        let mut cancel = Box::pin(cancel_once.cancel());
        assert_eq!(cancel.as_mut().poll(&mut cx), Poll::Ready(()));

        active_repeat.destroy();
        let mut join = Box::pin(active_repeat.join());
        assert_eq!(join.as_mut().poll(&mut cx), Poll::Ready(None));

        completed_repeat.destroy();
        let mut join = Box::pin(completed_repeat.join());
        assert_eq!(join.as_mut().poll(&mut cx), Poll::Ready(Some(())));

        let mut cancel = Box::pin(cancel_repeat.cancel());
        assert_eq!(cancel.as_mut().poll(&mut cx), Poll::Ready(()));
    }
}
