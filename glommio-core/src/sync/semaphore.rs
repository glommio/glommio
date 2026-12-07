//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.

use crate::{
    error::SemaphoreError,
    sync::wait_queue::{wake_all, Pick, WaitNode, WaitQueue, Wakers},
};
use alloc::rc::Rc;
use core::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use pin_project::{pin_project, pinned_drop};

type Result<T> = core::result::Result<T, SemaphoreError>;

/// A future waiting for units. Its node carries how many it waits for.
#[pin_project(PinnedDrop)]
#[derive(Debug)]
struct Waiter<'a> {
    #[pin]
    node: WaitNode<u64>,
    semaphore: &'a Semaphore,
}

impl<'a> Waiter<'a> {
    fn new(units: u64, semaphore: &'a Semaphore) -> Waiter<'a> {
        Waiter {
            node: WaitNode::new(units),
            semaphore,
        }
    }
}

#[pinned_drop]
impl PinnedDrop for Waiter<'_> {
    /// A waiter that was woken and goes without taking its units passes the
    /// wakeup on. One still waiting leaves the queue.
    ///
    /// # Safety
    ///
    /// `this.node` only ever parks in `this.semaphore.state`'s wait queue, so
    /// cancelling it from that queue satisfies [`WaitQueue::cancel`].
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if this.node.is_woken() {
            process_wakes(this.semaphore, 0);
        } else if this.node.is_parked() {
            let mut state = this.semaphore.state.borrow_mut();
            unsafe { state.waiters.cancel(this.node.as_ref()) };
        }
    }
}

impl Future for Waiter<'_> {
    type Output = Result<()>;

    /// Polls unit availability and parks in the semaphore's wait queue when
    /// insufficient units are free.
    ///
    /// # Safety
    ///
    /// `node` only ever parks in `this.semaphore.state`'s wait queue, so
    /// cancelling it from that queue satisfies [`WaitQueue::cancel`].
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let node = this.node.as_ref();
        let mut prepared: Option<Waker> = None;

        loop {
            let mut sem_state = this.semaphore.state.borrow_mut();
            match sem_state.try_acquire(*node.tag()) {
                Err(x) => {
                    node.take_woken();
                    unsafe { sem_state.waiters.cancel(node) };
                    drop(sem_state);
                    drop(prepared);
                    return Poll::Ready(Err(x));
                }
                Ok(true) => {
                    node.take_woken();
                    unsafe { sem_state.waiters.cancel(node) };
                    drop(sem_state);
                    if let Some(waker) = prepared.take() {
                        let units = *node.tag();
                        let refund = scopeguard::guard((), |()| {
                            process_wakes(this.semaphore, units);
                        });
                        drop(waker);
                        scopeguard::ScopeGuard::into_inner(refund);
                    }
                    return Poll::Ready(Ok(()));
                }
                Ok(false) => {
                    if let Some(waker) = prepared.take() {
                        let was_woken = node.take_woken();
                        let displaced = sem_state.waiters.park_with(node, waker);
                        drop(sem_state);
                        let wake_on_exit = was_woken
                            .then(|| scopeguard::guard((), |()| process_wakes(this.semaphore, 0)));
                        drop(displaced);
                        drop(wake_on_exit);
                        return Poll::Pending;
                    }
                    if node.is_parked() && node.will_wake(cx.waker()) {
                        debug_assert!(!node.is_woken());
                        return Poll::Pending;
                    }
                    drop(sem_state);
                    prepared = Some(cx.waker().clone());
                }
            }
        }
    }
}

#[derive(Debug)]
struct SemaphoreState {
    avail: u64,
    closed: bool,
    waiters: WaitQueue<u64>,
}

impl SemaphoreState {
    fn new(avail: u64) -> Self {
        SemaphoreState {
            avail,
            closed: false,
            waiters: WaitQueue::new(),
        }
    }

    fn available(&self) -> u64 {
        self.avail
    }

    fn try_acquire(&mut self, units: u64) -> Result<bool> {
        if self.closed {
            return Err(SemaphoreError::Closed {
                requested: units,
                available: self.avail,
            });
        }

        if self.avail >= units {
            self.avail -= units;
            return Ok(true);
        }
        Ok(false)
    }

    /// Unlinks every waiter and returns their wakers, to be woken once the
    /// state is no longer borrowed.
    #[must_use = "the waiters are unlinked but not woken until these are called"]
    fn close(&mut self) -> Wakers {
        self.closed = true;

        let mut wakers = Wakers::new();
        self.waiters.dismiss_all(&mut wakers);
        wakers
    }

    fn signal(&mut self, units: u64) {
        self.avail += units;
    }
}

/// A RAII guard holding units acquired from a [`Semaphore`].
///
/// Units are released when the permit is dropped.
#[derive(Debug)]
#[must_use = "units are only held while the permit is alive. If unused then semaphore will \
              immediately release units"]
pub struct Permit<'a> {
    units: u64,
    sem: &'a Semaphore,
}

/// An owned RAII guard holding units acquired from an [`Rc<Semaphore>`].
///
/// Units are released when the permit is dropped.
#[derive(Debug)]
#[must_use = "units are only held while the permit is alive. If unused then semaphore will \
              immediately release units"]
pub struct StaticPermit {
    units: u64,
    sem: Rc<Semaphore>,
}

impl<'a> Permit<'a> {
    fn new(units: u64, sem: &'a Semaphore) -> Permit<'a> {
        Permit { units, sem }
    }
}

impl StaticPermit {
    fn new(units: u64, sem: Rc<Semaphore>) -> StaticPermit {
        StaticPermit { units, sem }
    }

    /// Closes the underlying semaphore that originated this permit.
    pub fn close(&self) {
        self.sem.close()
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        process_wakes(self.sem, self.units);
    }
}

impl Drop for StaticPermit {
    fn drop(&mut self) {
        process_wakes(&self.sem, self.units);
    }
}

/// Wakes the waiters the available units can satisfy, front to back. Each is
/// unlinked before any is woken, and woken only once the state is no longer
/// borrowed, so a waker can neither leave its waiter linked nor find the
/// semaphore borrowed.
fn process_wakes(sem: &Semaphore, units: u64) {
    let mut wakers = Wakers::new();
    {
        let mut state = sem.state.borrow_mut();
        state.signal(units);

        let mut available_units = state.avail;
        state.waiters.wake_while(
            |&units| {
                if available_units == 0 {
                    Pick::Stop
                } else if units <= available_units {
                    available_units -= units;
                    Pick::Wake
                } else {
                    Pick::Skip
                }
            },
            &mut wakers,
        );
    }
    wake_all(wakers);
}

/// A single-threaded counting semaphore requiring only `core` and `alloc`.
#[derive(Debug)]
pub struct Semaphore {
    state: RefCell<SemaphoreState>,
}

impl Semaphore {
    /// Creates a new semaphore with the specified amount of units.
    pub fn new(avail: u64) -> Semaphore {
        Semaphore {
            state: RefCell::new(SemaphoreState::new(avail)),
        }
    }

    /// Returns the amount of units currently available in this semaphore.
    pub fn available(&self) -> u64 {
        self.state.borrow().available()
    }

    /// Suspends until a [`Permit`] can be acquired with the specified amount of
    /// units.
    pub async fn acquire_permit(&self, units: u64) -> Result<Permit<'_>> {
        self.acquire(units).await?;
        Ok(Permit::new(units, self))
    }

    /// Suspends until a [`StaticPermit`] can be acquired with the specified
    /// amount of units.
    pub async fn acquire_static_permit(self: &Rc<Self>, units: u64) -> Result<StaticPermit> {
        self.acquire(units).await?;
        Ok(StaticPermit::new(units, self.clone()))
    }

    /// Acquires the specified amount of units from this semaphore.
    ///
    /// Fast path tries to acquire immediately without constructing a waiter
    /// when no other waiters are queued.
    pub async fn acquire(&self, units: u64) -> Result<()> {
        let waiter = {
            let mut state = self.state.borrow_mut();
            if state.waiters.is_empty() && state.try_acquire(units)? {
                return Ok(());
            }
            Waiter::new(units, self)
        };

        waiter.await
    }

    /// Attempts to acquire `units` immediately without suspending.
    pub fn try_acquire(&self, units: u64) -> Result<bool> {
        let mut state = self.state.borrow_mut();

        if state.waiters.is_empty() && state.try_acquire(units)? {
            return Ok(true);
        }

        Ok(false)
    }

    /// Attempts to acquire a [`Permit`] immediately without suspending.
    pub fn try_acquire_permit(&self, units: u64) -> Result<Permit<'_>> {
        let mut state = self.state.borrow_mut();

        if state.waiters.is_empty() && state.try_acquire(units)? {
            return Ok(Permit::new(units, self));
        }
        Err(SemaphoreError::WouldBlock {
            requested: units,
            available: state.available(),
        })
    }

    /// Attempts to acquire a [`StaticPermit`] immediately without suspending.
    pub fn try_acquire_static_permit(self: &Rc<Self>, units: u64) -> Result<StaticPermit> {
        let mut state = self.state.borrow_mut();

        if state.waiters.is_empty() && state.try_acquire(units)? {
            return Ok(StaticPermit::new(units, self.clone()));
        }
        Err(SemaphoreError::WouldBlock {
            requested: units,
            available: state.available(),
        })
    }

    /// Signals the semaphore to release the specified amount of units.
    pub fn signal(&self, units: u64) {
        process_wakes(self, units);
    }

    /// Closes the semaphore, dismissing all waiting tasks with
    /// [`SemaphoreError::Closed`].
    pub fn close(&self) {
        let wakers = self.state.borrow_mut().close();
        wake_all(wakers);
    }

    /// Whether the semaphore has been closed, by [`Self::close`] or by
    /// [`StaticPermit::close`]. A closed semaphore stays closed: every
    /// acquisition fails, and signalling units does not reopen it.
    pub fn is_closed(&self) -> bool {
        self.state.borrow().closed
    }

    pub(crate) fn waiters_count(&self) -> usize {
        self.state.borrow().waiters.len()
    }
}

impl Drop for Semaphore {
    /// Unlinks any leaked waiters without panicking if a waiter future was
    /// forgotten via [`core::mem::forget`].
    fn drop(&mut self) {
        let mut wakers = Wakers::new();
        self.state.get_mut().waiters.dismiss_all(&mut wakers);
        drop(wakers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{boxed::Box, sync::Arc};
    use core::{
        pin::pin,
        sync::atomic::{AtomicBool, Ordering},
        task::{RawWaker, RawWakerVTable},
    };
    use std::panic::{self, AssertUnwindSafe};

    /// Regression test: if `Waker::clone` signals enough units for retry to
    /// debit the semaphore and dropping the cloned waker then unwinds, the
    /// deducted units must be refunded instead of leaked.
    #[test]
    fn panicking_prepared_waker_drop_refunds_acquired_units() {
        std::thread_local! {
            static ON_CLONE: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        }

        /// Clones the thread-safe `Arc<AtomicBool>` waker state and fires the
        /// scoped thread-local clone hook on the test thread.
        ///
        /// # Safety
        /// `ptr` must originate from `Arc::into_raw` for `AtomicBool` and
        /// remain live for the duration of the `RawWaker`.
        unsafe fn raw_clone(ptr: *const ()) -> RawWaker {
            let flag = ptr as *const AtomicBool;
            Arc::increment_strong_count(flag);
            let hook = ON_CLONE
                .try_with(|slot| slot.borrow_mut().take())
                .ok()
                .flatten();
            if let Some(hook) = hook {
                hook();
                (*flag).store(true, Ordering::Release);
            }
            RawWaker::new(ptr, &VTABLE)
        }

        /// Consumes one strong `Arc<AtomicBool>` reference on `wake`.
        ///
        /// # Safety
        /// `ptr` must transfer ownership of one strong `Arc<AtomicBool>` count.
        unsafe fn raw_wake(ptr: *const ()) {
            drop(Arc::from_raw(ptr as *const AtomicBool));
        }

        /// No-op `wake_by_ref` for the test waker.
        unsafe fn raw_wake_by_ref(_ptr: *const ()) {}

        /// Releases one strong `Arc<AtomicBool>` reference and triggers the
        /// test panic on the cloned prepared waker's drop.
        ///
        /// # Safety
        /// `ptr` must transfer ownership of one strong `Arc<AtomicBool>` count.
        unsafe fn raw_drop(ptr: *const ()) {
            let flag = Arc::from_raw(ptr as *const AtomicBool);
            let should_panic = flag.swap(false, Ordering::AcqRel);
            drop(flag);
            if should_panic {
                panic!("prepared waker drop panic");
            }
        }

        static VTABLE: RawWakerVTable =
            RawWakerVTable::new(raw_clone, raw_wake, raw_wake_by_ref, raw_drop);

        /// Constructs a thread-safe `Waker` backed by `flag`.
        ///
        /// # Safety
        /// `VTABLE` upholds `RawWakerVTable`'s thread-safety and reference
        /// counting contracts using `Arc<AtomicBool>` and `thread_local!`.
        fn make_waker(flag: Arc<AtomicBool>) -> Waker {
            unsafe { Waker::from_raw(RawWaker::new(Arc::into_raw(flag).cast(), &VTABLE)) }
        }

        let _clear = scopeguard::guard((), |()| {
            let _ = ON_CLONE.try_with(|slot| slot.borrow_mut().take());
        });

        let sem = Rc::new(Semaphore::new(0));
        let sem_for_clone = sem.clone();
        ON_CLONE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || sem_for_clone.signal(1)));
        });
        let waker = make_waker(Arc::new(AtomicBool::new(false)));

        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            let mut fut = pin!(sem.acquire_permit(1));
            let mut cx = Context::from_waker(&waker);
            let _ = fut.as_mut().poll(&mut cx);
        }));
        assert!(result.is_err());
        assert_eq!(sem.available(), 1, "units must be refunded on unwind");
        let _permit = sem
            .try_acquire_permit(1)
            .expect("refunded unit is acquirable");
    }
}
