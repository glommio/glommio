//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! Single-core async read-write lock requiring only `core` and `alloc`.

use crate::{
    error::LockError,
    sync::wait_queue::{wake_all, Pick, WaitNode, WaitQueue, Wakers},
};
use core::{
    cell::{Ref, RefCell, RefMut},
    fmt::Debug,
    future::Future,
    ops::{Deref, DerefMut},
    pin::Pin,
    task::{Context, Poll, Waker},
};
use pin_project::{pin_project, pinned_drop};

/// Result alias for suspending lock operations.
pub type LockResult<T> = Result<T, LockError>;

/// Result alias for non-suspending lock operations.
pub type TryLockResult<T> = Result<T, LockError>;

#[pin_project(PinnedDrop)]
#[derive(Debug)]
struct Waiter<'a, T> {
    #[pin]
    node: WaitNode<WaiterKind>,
    rw: &'a RwLock<T>,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum WaiterKind {
    Reader,
    Writer,
}

/// A single-threaded reader-writer lock allowing multiple concurrent readers or
/// at most one writer at any point in time.
///
/// Waiters are served in FIFO order: once a writer is waiting for the lock,
/// newly arriving readers wait behind it so overlapping readers cannot starve
/// writers. The lock is not reentrant: acquiring a second read guard on the
/// same fiber while holding a read guard can deadlock if a writer queues in
/// between, and requesting a write guard while holding any guard always
/// deadlocks.
#[derive(Debug)]
pub struct RwLock<T> {
    state: RefCell<State>,
    /// Stored inside an `Option` only so [`Self::into_inner`] can move the
    /// value out before `Drop` runs.
    value: RefCell<Option<T>>,
}

#[derive(Debug)]
struct State {
    /// Number of granted write accesses.
    writers: u32,
    /// Number of granted read accesses.
    readers: u32,
    /// Number of writer waiters currently linked in `waiters_queue`.
    queued_writers: usize,
    /// Number of writer waiters unlinked and marked woken, awaiting poll or
    /// drop.
    woken_writers: usize,
    /// Number of reader waiters unlinked and marked woken, awaiting poll or
    /// drop.
    woken_readers: usize,
    waiters_queue: WaitQueue<WaiterKind>,
    /// Set only by `close`, which refuses while any guard is live, so no
    /// guard ever sees it set.
    closed: bool,
}

impl<'a, T> Waiter<'a, T> {
    fn new(kind: WaiterKind, rw: &'a RwLock<T>) -> Self {
        Waiter {
            rw,
            node: WaitNode::new(kind),
        }
    }

    /// Takes a waiter that is still waiting out of the queue and updates the
    /// queued writer count if it was a linked writer.
    ///
    /// # Safety
    ///
    /// `node` only ever parks in its own `RwLock`'s wait queue, so cancelling
    /// it from `rw.waiters_queue` satisfies [`WaitQueue::cancel`].
    fn remove_from_waiting_queue(node: Pin<&WaitNode<WaiterKind>>, rw: &mut State) -> bool {
        let removed = unsafe { rw.waiters_queue.cancel(node) };
        if removed && *node.tag() == WaiterKind::Writer {
            debug_assert!(rw.queued_writers > 0);
            rw.queued_writers -= 1;
        }
        removed
    }
}

impl<T> Future for Waiter<'_, T> {
    type Output = LockResult<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let pinned_node = this.node.as_ref();
        let mut prepared: Option<Waker> = None;

        loop {
            let mut rw = this.rw.state.borrow_mut();
            let is_woken = pinned_node.is_woken();
            let attempt = match pinned_node.tag() {
                WaiterKind::Writer => rw.try_write_waiter(is_woken),
                WaiterKind::Reader => rw.try_read_waiter(is_woken),
            };
            match attempt {
                Err(err) => {
                    rw.consume_woken(pinned_node);
                    Self::remove_from_waiting_queue(pinned_node, &mut rw);
                    drop(rw);
                    drop(prepared);
                    return Poll::Ready(Err(err));
                }
                Ok(true) => {
                    rw.consume_woken(pinned_node);
                    Self::remove_from_waiting_queue(pinned_node, &mut rw);
                    rw.debug_assert_invariants();
                    drop(rw);
                    if let Some(waker) = prepared.take() {
                        let kind = *pinned_node.tag();
                        let rollback = scopeguard::guard((), |()| {
                            let mut state = this.rw.state.borrow_mut();
                            match kind {
                                WaiterKind::Writer => {
                                    debug_assert!(state.writers > 0);
                                    state.writers -= 1;
                                }
                                WaiterKind::Reader => {
                                    debug_assert!(state.readers > 0);
                                    state.readers -= 1;
                                }
                            }
                            let wakers = RwLock::<T>::wake_up_fibers(&mut state);
                            drop(state);
                            wake_all(wakers);
                        });
                        drop(waker);
                        scopeguard::ScopeGuard::into_inner(rollback);
                    }
                    return Poll::Ready(Ok(()));
                }
                Ok(false) => {
                    if let Some(waker) = prepared.take() {
                        let was_woken = rw.consume_woken(pinned_node);
                        debug_assert!(
                            !was_woken,
                            "a woken waiter reserves its turn and must acquire unless closed"
                        );
                        let displaced = rw.park_with(pinned_node, waker);
                        if was_woken {
                            let wakers = RwLock::<T>::wake_up_fibers(&mut rw);
                            rw.debug_assert_invariants();
                            drop(rw);
                            drop_and_wake_all(displaced, wakers);
                        } else {
                            rw.debug_assert_invariants();
                            drop(rw);
                            drop(displaced);
                        }
                        return Poll::Pending;
                    }
                    if pinned_node.is_parked() && pinned_node.will_wake(cx.waker()) {
                        debug_assert!(!pinned_node.is_woken());
                        return Poll::Pending;
                    }
                    drop(rw);
                    prepared = Some(cx.waker().clone());
                }
            }
        }
    }
}

/// Drops an optional displaced or cancelled waker and wakes every waker in
/// `wakers` outside any lock state borrow.
///
/// With the `std` feature enabled, both the drop and all wake calls share a
/// single panic boundary: every waker is still woken even if dropping
/// `dropped` or waking an earlier waiter panics, secondary panics (and all
/// panics when already unwinding) are suppressed, and at most the first panic
/// is resumed when not already unwinding.
///
/// Without `std`, `core` provides no unwind containment; on `panic = "unwind"`
/// a drop guard still drains and wakes `wakers` if dropping `dropped` or an
/// earlier wake panics (standard Rust double-panic rules apply if a second
/// panic occurs while unwinding), and on `panic = "abort"` each operation runs
/// directly.
fn drop_and_wake_all(dropped: Option<Waker>, wakers: Wakers) {
    #[cfg(feature = "std")]
    {
        use std::panic::{self, AssertUnwindSafe};

        if dropped.is_none() && wakers.is_empty() {
            return;
        }
        let unwinding = std::thread::panicking();
        let mut panicked = None;
        if let Some(waker) = dropped {
            if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(move || drop(waker))) {
                if !unwinding {
                    panicked = Some(payload);
                } else {
                    let _ = panic::catch_unwind(AssertUnwindSafe(move || drop(payload)));
                }
            }
        }
        for waker in wakers {
            if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(move || waker.wake())) {
                if !unwinding && panicked.is_none() {
                    panicked = Some(payload);
                } else {
                    let _ = panic::catch_unwind(AssertUnwindSafe(move || drop(payload)));
                }
            }
        }
        if let Some(payload) = panicked {
            panic::resume_unwind(payload);
        }
    }

    #[cfg(not(feature = "std"))]
    {
        let wake_guard = scopeguard::guard(wakers, wake_all);
        drop(dropped);
        drop(wake_guard);
    }
}

#[pinned_drop]
impl<T> PinnedDrop for Waiter<'_, T> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        let pinned_node = this.node.as_ref();
        if pinned_node.is_woken() {
            let mut state = this.rw.state.borrow_mut();
            state.consume_woken(pinned_node);
            if !state.closed {
                let wakers = RwLock::<T>::wake_up_fibers(&mut state);
                state.debug_assert_invariants();
                drop(state);
                wake_all(wakers);
            }
        } else if pinned_node.is_parked() {
            let mut state = this.rw.state.borrow_mut();
            let removed = Waiter::<T>::remove_from_waiting_queue(pinned_node, &mut state);
            let cancelled_waker = pinned_node.take_waker();
            let wakers = if removed && *pinned_node.tag() == WaiterKind::Writer && !state.closed {
                let wakers = RwLock::<T>::wake_up_fibers(&mut state);
                state.debug_assert_invariants();
                wakers
            } else {
                Wakers::new()
            };
            drop(state);
            drop_and_wake_all(cancelled_waker, wakers);
        }
    }
}

impl State {
    fn new() -> Self {
        State {
            writers: 0,
            readers: 0,
            queued_writers: 0,
            woken_writers: 0,
            woken_readers: 0,
            closed: false,
            waiters_queue: WaitQueue::new(),
        }
    }

    fn debug_assert_invariants(&self) {
        if self.closed {
            return;
        }
        debug_assert!(!(self.readers > 0 && self.writers > 0));
        debug_assert!(self.writers <= 1);
        debug_assert!(self.woken_writers <= 1);
        debug_assert!(
            !(self.woken_writers > 0
                && (self.writers > 0 || self.readers > 0 || self.woken_readers > 0))
        );
        debug_assert!(!(self.woken_readers > 0 && (self.writers > 0 || self.woken_writers > 0)));
        #[cfg(test)]
        debug_assert_eq!(
            self.queued_writers,
            self.waiters_queue
                .tags()
                .filter(|kind| **kind == WaiterKind::Writer)
                .count()
        );
    }

    fn park_with(&mut self, node: Pin<&WaitNode<WaiterKind>>, waker: Waker) -> Option<Waker> {
        let was_parked = node.is_parked();
        let displaced = self.waiters_queue.park_with(node, waker);
        if !was_parked && *node.tag() == WaiterKind::Writer {
            self.queued_writers += 1;
        }
        displaced
    }

    fn consume_woken(&mut self, node: Pin<&WaitNode<WaiterKind>>) -> bool {
        if !node.take_woken() {
            return false;
        }
        if !self.closed {
            match node.tag() {
                WaiterKind::Reader => {
                    debug_assert!(self.woken_readers > 0);
                    self.woken_readers -= 1;
                }
                WaiterKind::Writer => {
                    debug_assert!(self.woken_writers > 0);
                    self.woken_writers -= 1;
                }
            }
        }
        true
    }

    fn dismiss_all(&mut self, wakers: &mut Wakers) {
        self.waiters_queue.dismiss_all(wakers);
        self.queued_writers = 0;
        self.woken_writers = 0;
        self.woken_readers = 0;
    }

    fn try_read(&mut self) -> LockResult<bool> {
        self.try_read_waiter(false)
    }

    fn try_read_waiter(&mut self, is_woken: bool) -> LockResult<bool> {
        if self.closed {
            return Err(LockError::Closed);
        }

        debug_assert!(!(self.readers > 0 && self.writers > 0));

        let blocked_by_writer =
            self.writers > 0 || self.woken_writers > 0 || (!is_woken && self.queued_writers > 0);
        if !blocked_by_writer {
            self.readers += 1;
            return Ok(true);
        }

        Ok(false)
    }

    fn try_write(&mut self) -> LockResult<bool> {
        self.try_write_waiter(false)
    }

    fn try_write_waiter(&mut self, is_woken: bool) -> LockResult<bool> {
        if self.closed {
            return Err(LockError::Closed);
        }

        debug_assert!(!(self.readers > 0 && self.writers > 0));

        let can_acquire = if is_woken {
            self.readers == 0 && self.writers == 0 && self.woken_readers == 0
        } else {
            self.readers == 0
                && self.writers == 0
                && self.woken_writers == 0
                && self.woken_readers == 0
                && self.waiters_queue.is_empty()
        };
        if can_acquire {
            self.writers += 1;
            return Ok(true);
        }

        Ok(false)
    }
}

/// RAII structure used to release shared read access of an [`RwLock`] when
/// dropped.
#[derive(Debug)]
#[must_use = "if unused the RwLock will immediately unlock"]
pub struct RwLockReadGuard<'a, T> {
    rw: &'a RwLock<T>,
    value_ref: Option<Ref<'a, Option<T>>>,
}

impl<T> Deref for RwLockReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.value_ref.as_deref().and_then(Option::as_ref).unwrap()
    }
}

impl<T> Drop for RwLockReadGuard<'_, T> {
    /// Releases the borrow on the protected value before waking waiters so an
    /// inline waker that polls a waiting writer can borrow the value without
    /// panicking.
    fn drop(&mut self) {
        self.value_ref = None;
        let mut state = self.rw.state.borrow_mut();
        debug_assert!(!state.closed && state.readers > 0);
        state.readers -= 1;

        let wakers = RwLock::<T>::wake_up_fibers(&mut state);
        drop(state);
        wake_all(wakers);
    }
}

/// RAII structure used to release exclusive write access of an [`RwLock`] when
/// dropped.
#[must_use = "if unused the RwLock will immediately unlock"]
#[derive(Debug)]
pub struct RwLockWriteGuard<'a, T> {
    rw: &'a RwLock<T>,
    value_ref: Option<RefMut<'a, Option<T>>>,
}

impl<T> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.value_ref.as_deref().and_then(Option::as_ref).unwrap()
    }
}

impl<T> DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.value_ref
            .as_deref_mut()
            .and_then(Option::as_mut)
            .unwrap()
    }
}

impl<T> Drop for RwLockWriteGuard<'_, T> {
    /// Releases the mutable borrow on the protected value before waking
    /// waiters so an inline waker that polls a waiting reader or writer can
    /// borrow the value without panicking.
    fn drop(&mut self) {
        self.value_ref = None;
        let mut state = self.rw.state.borrow_mut();
        debug_assert!(!state.closed && state.writers > 0);
        state.writers -= 1;

        let wakers = RwLock::<T>::wake_up_fibers(&mut state);
        drop(state);
        wake_all(wakers);
    }
}

impl<T> RwLock<T> {
    /// Creates a new unlocked `RwLock<T>`.
    pub fn new(value: T) -> Self {
        RwLock {
            state: RefCell::new(State::new()),
            value: RefCell::new(Some(value)),
        }
    }

    /// Returns a mutable reference to the underlying data.
    pub fn get_mut(&mut self) -> LockResult<&mut T> {
        if self.state.get_mut().closed {
            return Err(LockError::Closed);
        }

        Ok(self.value.get_mut().as_mut().unwrap())
    }

    /// Locks this `RwLock` with shared read access, suspending until no writer
    /// holds the lock or is waiting ahead of this caller.
    ///
    /// Acquiring a second read guard on the same fiber while holding a read
    /// guard can deadlock if a writer queues between the two calls.
    pub async fn read(&self) -> LockResult<RwLockReadGuard<'_, T>> {
        let waiter = {
            let mut state = self.state.borrow_mut();
            let try_result = state.try_read()?;

            if try_result {
                return Ok(RwLockReadGuard {
                    rw: self,
                    value_ref: Some(self.value.borrow()),
                });
            }

            Waiter::new(WaiterKind::Reader, self)
        };

        waiter.await.map(|_| RwLockReadGuard {
            rw: self,
            value_ref: Some(self.value.borrow()),
        })
    }

    /// Locks this `RwLock` with exclusive write access, suspending until
    /// granted.
    pub async fn write(&self) -> LockResult<RwLockWriteGuard<'_, T>> {
        let waiter = {
            let mut state = self.state.borrow_mut();
            let try_result = state.try_write()?;

            if try_result {
                return Ok(RwLockWriteGuard {
                    rw: self,
                    value_ref: Some(self.value.borrow_mut()),
                });
            }

            Waiter::new(WaiterKind::Writer, self)
        };
        waiter.await?;

        Ok(RwLockWriteGuard {
            rw: self,
            value_ref: Some(self.value.borrow_mut()),
        })
    }

    /// Attempts to acquire shared read access without suspending.
    ///
    /// Returns [`LockError::WouldBlock`] if a writer currently holds the lock
    /// or is waiting ahead of this caller.
    pub fn try_read(&self) -> TryLockResult<RwLockReadGuard<'_, T>> {
        let mut state = self.state.borrow_mut();
        let try_result = state.try_read()?;

        if try_result {
            return Ok(RwLockReadGuard {
                rw: self,
                value_ref: Some(self.value.borrow()),
            });
        }

        Err(LockError::WouldBlock)
    }

    /// Attempts to acquire exclusive write access without suspending.
    ///
    /// Returns [`LockError::WouldBlock`] if any reader or writer currently
    /// holds the lock or any waiter is waiting ahead of this caller.
    pub fn try_write(&self) -> TryLockResult<RwLockWriteGuard<'_, T>> {
        let mut state = self.state.borrow_mut();
        let try_result = state.try_write()?;

        if try_result {
            return Ok(RwLockWriteGuard {
                rw: self,
                value_ref: Some(self.value.borrow_mut()),
            });
        }

        Err(LockError::WouldBlock)
    }

    /// Indicates whether this lock is closed.
    pub fn is_closed(&self) -> bool {
        self.state.borrow().closed
    }

    /// Closes this lock, dismissing any waiting tasks with [`LockError::Closed`].
    pub fn close(&self) -> LockResult<()> {
        let mut state = self.state.borrow_mut();
        if state.closed {
            return Ok(());
        }

        if state.writers > 0 || state.readers > 0 {
            return Err(LockError::CanNotBeClosed("Lock is still held by fiber(s)"));
        }

        state.closed = true;

        let mut wakers = Wakers::new();
        state.dismiss_all(&mut wakers);
        drop(state);
        wake_all(wakers);
        Ok(())
    }

    /// Consumes this lock, returning the underlying data.
    ///
    /// Taking `self` by value statically excludes any live guard or un-leaked
    /// waiter. Any guards or waiter futures that were leaked with
    /// [`core::mem::forget`] have their counts cleared and queue entries
    /// unlinked without panicking.
    pub fn into_inner(mut self) -> LockResult<T> {
        let state = self.state.get_mut();
        if state.closed {
            return Err(LockError::Closed);
        }
        state.readers = 0;
        state.writers = 0;
        state.closed = true;
        let mut wakers = Wakers::new();
        state.dismiss_all(&mut wakers);

        let value = self
            .value
            .get_mut()
            .take()
            .expect("value is present until into_inner consumes it");
        drop(wakers);
        Ok(value)
    }

    /// Unlinks the waiters to wake and returns their wakers, to be woken once
    /// the state is no longer borrowed: a waker can then neither leave its
    /// waiter linked nor find the lock borrowed.
    ///
    /// Waiters are woken strictly in FIFO order without waking a writer
    /// concurrently with readers. With a writer holding or already woken for
    /// the lock, nobody is woken. With readers holding or already woken for
    /// the lock, only leading readers before the first queued writer are
    /// woken. With the lock completely idle, either all leading readers before
    /// the first queued writer or the single leading writer is woken.
    #[must_use = "the waiters are unlinked but not woken until these are called"]
    fn wake_up_fibers(rw: &mut State) -> Wakers {
        let mut wakers = Wakers::new();
        if rw.closed || rw.waiters_queue.is_empty() || rw.writers > 0 || rw.woken_writers > 0 {
            return wakers;
        }
        rw.waiters_queue.wake_while(
            |kind| {
                if rw.woken_writers > 0 {
                    return Pick::Stop;
                }
                match kind {
                    WaiterKind::Reader => {
                        rw.woken_readers += 1;
                        Pick::Wake
                    }
                    WaiterKind::Writer => {
                        if rw.readers > 0 || rw.woken_readers > 0 {
                            Pick::Stop
                        } else {
                            debug_assert!(rw.queued_writers > 0);
                            rw.queued_writers -= 1;
                            rw.woken_writers += 1;
                            Pick::Wake
                        }
                    }
                }
            },
            &mut wakers,
        );
        rw.debug_assert_invariants();
        wakers
    }

    pub(crate) fn waiters_count(&self) -> usize {
        self.state.borrow().waiters_queue.len()
    }
}

impl<T: Default> Default for RwLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> Drop for RwLock<T> {
    /// Marks the lock closed on drop and unlinks any leaked waiters without
    /// panicking if a guard or waiter future was forgotten via
    /// [`core::mem::forget`].
    fn drop(&mut self) {
        let state = self.state.get_mut();
        state.readers = 0;
        state.writers = 0;
        state.closed = true;
        let mut wakers = Wakers::new();
        state.dismiss_all(&mut wakers);
        drop(wakers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `close` refuses while a writer holds the lock, so a write guard can
    /// never see the lock closed and writing through it has no reason to look
    /// at the lock state at all.
    #[test]
    fn writing_through_a_guard_does_not_touch_the_lock_state() {
        let rw = RwLock::new(1);
        let mut guard = rw.try_write().unwrap();
        assert!(rw.close().is_err());
        {
            let _state = rw.state.borrow_mut();
            *guard += 1;
        }
        drop(guard);
        assert_eq!(*rw.try_write().unwrap(), 2);
    }

    /// Safe code can `mem::forget` a guard and then consume or drop the lock.
    /// Neither `into_inner` nor `Drop` may panic or abort, while `close(&self)`
    /// continues to refuse while a guard is still held.
    #[test]
    fn forgotten_guards_do_not_panic_on_into_inner_or_drop() {
        let rw = RwLock::new(42);
        let read_guard = rw.try_read().unwrap();
        assert!(matches!(rw.close(), Err(LockError::CanNotBeClosed(_))));
        core::mem::forget(read_guard);
        assert!(matches!(rw.close(), Err(LockError::CanNotBeClosed(_))));
        assert_eq!(rw.into_inner().unwrap(), 42);

        let rw = RwLock::new(99);
        let write_guard = rw.try_write().unwrap();
        assert!(matches!(rw.close(), Err(LockError::CanNotBeClosed(_))));
        core::mem::forget(write_guard);
        assert_eq!(rw.into_inner().unwrap(), 99);

        let rw = RwLock::new(7);
        let leaked = rw.try_write().unwrap();
        core::mem::forget(leaked);
        drop(rw);
    }

    /// Regression test: forgetting multiple parked waiter futures and then
    /// releasing the holder leaves a waiter linked in the queue; consuming or
    /// dropping the lock must unlink it instead of panicking.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "intentionally leaks boxed waiter futures via mem::forget"
    )]
    fn forgotten_waiters_do_not_panic_on_into_inner_or_drop() {
        use alloc::boxed::Box;

        let rw = Box::leak(Box::new(RwLock::new(11u32)));
        let guard = rw.try_write().unwrap();
        let mut w1 = Box::pin(rw.write());
        let mut w2 = Box::pin(rw.write());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(w1.as_mut().poll(&mut cx).is_pending());
        assert!(w2.as_mut().poll(&mut cx).is_pending());
        core::mem::forget(w1);
        core::mem::forget(w2);
        drop(guard);
        let owned = unsafe { Box::from_raw(rw as *mut RwLock<u32>) };
        assert_eq!((*owned).into_inner().unwrap(), 11);

        let rw = Box::leak(Box::new(RwLock::new(22u32)));
        let guard = rw.try_write().unwrap();
        let mut w1 = Box::pin(rw.write());
        let mut w2 = Box::pin(rw.write());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(w1.as_mut().poll(&mut cx).is_pending());
        assert!(w2.as_mut().poll(&mut cx).is_pending());
        core::mem::forget(w1);
        core::mem::forget(w2);
        drop(guard);
        drop(unsafe { Box::from_raw(rw as *mut RwLock<u32>) });
    }

    /// Regression test: if `Waker::clone` releases the active holder so retry
    /// increments `writers` or `readers`, and dropping the cloned waker then
    /// unwinds, the lock count must be released instead of wedging the lock.
    #[test]
    fn panicking_prepared_waker_drop_releases_acquired_lock() {
        use alloc::sync::Arc;
        use core::{
            cell::Cell,
            pin::pin,
            sync::atomic::{AtomicBool, Ordering},
            task::{RawWaker, RawWakerVTable},
        };
        use std::panic::{self, AssertUnwindSafe};

        type ReleaseHook = (unsafe fn(*mut ()), *mut ());

        std::thread_local! {
            static ON_CLONE: Cell<Option<ReleaseHook>> = const { Cell::new(None) };
        }

        /// Drops a stack-resident `RefCell<Option<RwLockWriteGuard<'_, u32>>>`.
        ///
        /// # Safety
        /// `slot` must point to a live `RefCell<Option<RwLockWriteGuard<'_, u32>>>`
        /// on the test thread's stack while `ON_CLONE` is active.
        unsafe fn release_guard(slot: *mut ()) {
            let slot = &*(slot as *const RefCell<Option<RwLockWriteGuard<'_, u32>>>);
            drop(slot.borrow_mut().take());
        }

        /// Clones the thread-safe `Arc<AtomicBool>` waker state and fires the
        /// scoped thread-local release hook on the test thread.
        ///
        /// # Safety
        /// `ptr` must originate from `Arc::into_raw` for `AtomicBool` and
        /// remain live for the duration of the `RawWaker`.
        unsafe fn raw_clone(ptr: *const ()) -> RawWaker {
            let flag = ptr as *const AtomicBool;
            Arc::increment_strong_count(flag);
            let hook = ON_CLONE.try_with(Cell::take).ok().flatten();
            if let Some((f, arg)) = hook {
                f(arg);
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

        /// Releases one strong `Arc<AtomicBool>` reference and panics once on
        /// the cloned prepared waker's drop.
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
        /// counting contracts via `Arc<AtomicBool>` and `thread_local!`.
        fn make_waker(flag: Arc<AtomicBool>) -> Waker {
            unsafe { Waker::from_raw(RawWaker::new(Arc::into_raw(flag).cast(), &VTABLE)) }
        }

        let rw = RwLock::new(5u32);
        {
            let guard_slot = RefCell::new(Some(rw.try_write().unwrap()));
            let _clear = scopeguard::guard((), |()| {
                let _ = ON_CLONE.try_with(Cell::take);
            });
            ON_CLONE.with(|slot| {
                slot.set(Some((
                    release_guard,
                    (&guard_slot as *const RefCell<Option<RwLockWriteGuard<'_, u32>>>) as *mut (),
                )));
            });
            let waker = make_waker(Arc::new(AtomicBool::new(false)));
            let res = panic::catch_unwind(AssertUnwindSafe(|| {
                let mut fut = pin!(rw.write());
                let mut cx = Context::from_waker(&waker);
                let _ = fut.as_mut().poll(&mut cx);
            }));
            assert!(res.is_err());
        }
        assert_eq!(
            *rw.try_write().expect("writer count must be rolled back"),
            5
        );

        {
            let guard_slot = RefCell::new(Some(rw.try_write().unwrap()));
            let _clear = scopeguard::guard((), |()| {
                let _ = ON_CLONE.try_with(Cell::take);
            });
            ON_CLONE.with(|slot| {
                slot.set(Some((
                    release_guard,
                    (&guard_slot as *const RefCell<Option<RwLockWriteGuard<'_, u32>>>) as *mut (),
                )));
            });
            let waker = make_waker(Arc::new(AtomicBool::new(false)));
            let res = panic::catch_unwind(AssertUnwindSafe(|| {
                let mut fut = pin!(rw.read());
                let mut cx = Context::from_waker(&waker);
                let _ = fut.as_mut().poll(&mut cx);
            }));
            assert!(res.is_err());
        }
        assert_eq!(
            *rw.try_write().expect("reader count must be rolled back"),
            5
        );
    }

    struct WakeFlag(core::sync::atomic::AtomicBool);

    impl std::task::Wake for WakeFlag {
        fn wake(self: alloc::sync::Arc<Self>) {
            self.0.store(true, core::sync::atomic::Ordering::Relaxed);
        }
    }

    fn flagged_waker() -> (alloc::sync::Arc<WakeFlag>, Waker) {
        let flag = alloc::sync::Arc::new(WakeFlag(core::sync::atomic::AtomicBool::new(false)));
        (flag.clone(), Waker::from(flag))
    }

    fn was_woken(flag: &WakeFlag) -> bool {
        flag.0.load(core::sync::atomic::Ordering::Relaxed)
    }

    fn assert_counts<T>(
        rw: &RwLock<T>,
        queued_writers: usize,
        woken_writers: usize,
        woken_readers: usize,
    ) {
        let state = rw.state.borrow();
        let actual_queued_writers = state
            .waiters_queue
            .tags()
            .filter(|kind| **kind == WaiterKind::Writer)
            .count();
        assert_eq!(state.queued_writers, actual_queued_writers);
        assert_eq!(state.queued_writers, queued_writers);
        assert_eq!(state.woken_writers, woken_writers);
        assert_eq!(state.woken_readers, woken_readers);
        state.debug_assert_invariants();
    }

    /// Regression test for #192: once a writer queues behind a reader, new
    /// `read()` and `try_read()` calls wait behind the writer until it runs.
    #[test]
    fn new_readers_wait_behind_queued_and_woken_writer() {
        use core::pin::pin;

        let rw = RwLock::new(1u32);
        let r0 = rw.try_read().unwrap();
        let mut w1 = pin!(rw.write());
        let mut r1 = pin!(rw.read());
        let (w1_flag, w1_waker) = flagged_waker();
        let (r1_flag, r1_waker) = flagged_waker();

        assert!(w1
            .as_mut()
            .poll(&mut Context::from_waker(&w1_waker))
            .is_pending());
        assert_counts(&rw, 1, 0, 0);

        assert!(matches!(rw.try_read(), Err(LockError::WouldBlock)));
        assert!(r1
            .as_mut()
            .poll(&mut Context::from_waker(&r1_waker))
            .is_pending());
        assert_counts(&rw, 1, 0, 0);

        drop(r0);
        assert!(was_woken(&w1_flag));
        assert!(!was_woken(&r1_flag));
        assert_counts(&rw, 0, 1, 0);

        assert!(matches!(rw.try_read(), Err(LockError::WouldBlock)));
        assert!(matches!(rw.try_write(), Err(LockError::WouldBlock)));
        assert!(r1
            .as_mut()
            .poll(&mut Context::from_waker(&r1_waker))
            .is_pending());

        let Poll::Ready(Ok(mut write_guard)) =
            w1.as_mut().poll(&mut Context::from_waker(&w1_waker))
        else {
            panic!("woken writer must acquire the lock");
        };
        assert_counts(&rw, 0, 0, 0);
        *write_guard = 2;
        assert!(!was_woken(&r1_flag));

        drop(write_guard);
        assert!(was_woken(&r1_flag));
        assert_counts(&rw, 0, 0, 1);

        let Poll::Ready(Ok(read_guard)) = r1.as_mut().poll(&mut Context::from_waker(&r1_waker))
        else {
            panic!("woken reader must acquire the lock");
        };
        assert_counts(&rw, 0, 0, 0);
        assert_eq!(*read_guard, 2);
        drop(read_guard);
    }

    /// Woken readers ahead of a queued writer must still acquire even though a
    /// writer is parked behind them, and the writer must not be woken until
    /// every woken reader in that batch has acquired and released (or dropped).
    #[test]
    fn woken_readers_acquire_before_queued_writer_even_if_one_drops_early() {
        use core::pin::pin;

        let rw = RwLock::new(10u32);
        let w0 = rw.try_write().unwrap();
        let mut r1 = pin!(rw.read());
        let mut r2 = pin!(rw.read());
        let mut w1 = pin!(rw.write());
        let mut r3 = pin!(rw.read());
        let (r1_flag, r1_waker) = flagged_waker();
        let (r2_flag, r2_waker) = flagged_waker();
        let (w1_flag, w1_waker) = flagged_waker();
        let (r3_flag, r3_waker) = flagged_waker();

        assert!(r1
            .as_mut()
            .poll(&mut Context::from_waker(&r1_waker))
            .is_pending());
        assert!(r2
            .as_mut()
            .poll(&mut Context::from_waker(&r2_waker))
            .is_pending());
        assert!(w1
            .as_mut()
            .poll(&mut Context::from_waker(&w1_waker))
            .is_pending());
        assert!(r3
            .as_mut()
            .poll(&mut Context::from_waker(&r3_waker))
            .is_pending());
        assert_counts(&rw, 1, 0, 0);

        drop(w0);
        assert!(was_woken(&r1_flag));
        assert!(was_woken(&r2_flag));
        assert!(!was_woken(&w1_flag));
        assert!(!was_woken(&r3_flag));
        assert_counts(&rw, 1, 0, 2);
        assert!(matches!(rw.try_read(), Err(LockError::WouldBlock)));
        assert!(matches!(rw.try_write(), Err(LockError::WouldBlock)));

        let Poll::Ready(Ok(g1)) = r1.as_mut().poll(&mut Context::from_waker(&r1_waker)) else {
            panic!("first woken reader must acquire");
        };
        assert_counts(&rw, 1, 0, 1);
        drop(g1);
        assert!(!was_woken(&w1_flag));
        assert_counts(&rw, 1, 0, 1);

        let Poll::Ready(Ok(g2)) = r2.as_mut().poll(&mut Context::from_waker(&r2_waker)) else {
            panic!("second woken reader must acquire");
        };
        assert_counts(&rw, 1, 0, 0);
        assert!(!was_woken(&w1_flag));

        drop(g2);
        assert!(was_woken(&w1_flag));
        assert!(!was_woken(&r3_flag));
        assert_counts(&rw, 0, 1, 0);

        let Poll::Ready(Ok(gw)) = w1.as_mut().poll(&mut Context::from_waker(&w1_waker)) else {
            panic!("woken writer must acquire");
        };
        assert_counts(&rw, 0, 0, 0);
        drop(gw);
        assert!(was_woken(&r3_flag));
        assert_counts(&rw, 0, 0, 1);

        let Poll::Ready(Ok(g3)) = r3.as_mut().poll(&mut Context::from_waker(&r3_waker)) else {
            panic!("trailing reader must acquire");
        };
        assert_counts(&rw, 0, 0, 0);
        drop(g3);
    }

    /// Cancelling the head queued writer while a reader holds the lock must
    /// immediately wake any readers that were blocked behind it, stopping at
    /// the next queued writer.
    #[test]
    fn cancelling_queued_writer_wakes_blocked_readers_immediately() {
        use alloc::boxed::Box;

        let rw = RwLock::new(());
        let r0 = rw.try_read().unwrap();
        let mut w1 = Box::pin(rw.write());
        let mut w2 = Box::pin(rw.write());
        let mut r1 = Box::pin(rw.read());
        let mut r2 = Box::pin(rw.read());
        let mut w3 = Box::pin(rw.write());
        let (r1_flag, r1_waker) = flagged_waker();
        let (r2_flag, r2_waker) = flagged_waker();
        let (w3_flag, w3_waker) = flagged_waker();

        assert!(w1
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        assert!(w2
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        assert!(r1
            .as_mut()
            .poll(&mut Context::from_waker(&r1_waker))
            .is_pending());
        assert!(r2
            .as_mut()
            .poll(&mut Context::from_waker(&r2_waker))
            .is_pending());
        assert!(w3
            .as_mut()
            .poll(&mut Context::from_waker(&w3_waker))
            .is_pending());
        assert_counts(&rw, 3, 0, 0);

        drop(w1);
        assert_counts(&rw, 2, 0, 0);
        assert!(!was_woken(&r1_flag));
        assert!(!was_woken(&r2_flag));

        drop(w2);
        assert_counts(&rw, 1, 0, 2);
        assert!(was_woken(&r1_flag));
        assert!(was_woken(&r2_flag));
        assert!(!was_woken(&w3_flag));

        let Poll::Ready(Ok(g1)) = r1.as_mut().poll(&mut Context::from_waker(&r1_waker)) else {
            panic!("r1 must acquire concurrently with r0");
        };
        let Poll::Ready(Ok(g2)) = r2.as_mut().poll(&mut Context::from_waker(&r2_waker)) else {
            panic!("r2 must acquire concurrently with r0");
        };
        assert_counts(&rw, 1, 0, 0);
        assert!(!was_woken(&w3_flag));

        drop(r0);
        drop(g1);
        assert!(!was_woken(&w3_flag));
        drop(g2);
        assert!(was_woken(&w3_flag));
        assert_counts(&rw, 0, 1, 0);
        let Poll::Ready(Ok(gw3)) = w3.as_mut().poll(&mut Context::from_waker(&w3_waker)) else {
            panic!("w3 must acquire once all readers release");
        };
        drop(gw3);
        assert_counts(&rw, 0, 0, 0);
    }

    /// Dropping all woken readers without polling passes the wakeup to the
    /// queued writer, and dropping a woken writer without polling wakes the
    /// readers behind it.
    #[test]
    fn cancelling_woken_waiters_passes_turn_in_fifo_order() {
        use alloc::boxed::Box;

        let rw = RwLock::new(());
        let w0 = rw.try_write().unwrap();
        let mut r1 = Box::pin(rw.read());
        let mut r2 = Box::pin(rw.read());
        let mut w1 = Box::pin(rw.write());
        let mut r3 = Box::pin(rw.read());
        let (w1_flag, w1_waker) = flagged_waker();
        let (r3_flag, r3_waker) = flagged_waker();

        assert!(r1
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        assert!(r2
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        assert!(w1
            .as_mut()
            .poll(&mut Context::from_waker(&w1_waker))
            .is_pending());
        assert!(r3
            .as_mut()
            .poll(&mut Context::from_waker(&r3_waker))
            .is_pending());

        drop(w0);
        assert_counts(&rw, 1, 0, 2);
        assert!(!was_woken(&w1_flag));

        drop(r1);
        assert_counts(&rw, 1, 0, 1);
        assert!(!was_woken(&w1_flag));

        drop(r2);
        assert_counts(&rw, 0, 1, 0);
        assert!(was_woken(&w1_flag));
        assert!(!was_woken(&r3_flag));

        drop(w1);
        assert_counts(&rw, 0, 0, 1);
        assert!(was_woken(&r3_flag));
        let Poll::Ready(Ok(g3)) = r3.as_mut().poll(&mut Context::from_waker(&r3_waker)) else {
            panic!("r3 must acquire after woken w1 is dropped");
        };
        drop(g3);
        assert_counts(&rw, 0, 0, 0);
    }

    /// Closing a lock while a woken reader or writer has not yet polled or
    /// dropped must not underflow woken counters when that waiter later polls
    /// or drops.
    #[test]
    fn close_with_woken_waiters_does_not_underflow_on_poll_or_drop() {
        use alloc::boxed::Box;

        let rw = RwLock::new(());
        let guard = rw.try_write().unwrap();
        let mut w1 = Box::pin(rw.write());
        let mut r1 = Box::pin(rw.read());
        assert!(w1
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        assert!(r1
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        drop(guard);
        assert_counts(&rw, 0, 1, 0);

        rw.close().unwrap();
        assert!(matches!(
            w1.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(LockError::Closed))
        ));
        drop(w1);
        drop(r1);

        let rw = RwLock::new(());
        let guard = rw.try_write().unwrap();
        let mut r1 = Box::pin(rw.read());
        let mut w1 = Box::pin(rw.write());
        assert!(r1
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        assert!(w1
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        drop(guard);
        assert_counts(&rw, 1, 0, 1);

        rw.close().unwrap();
        drop(r1);
        drop(w1);
    }

    /// Regression test: if a parked writer is re-polled with a new waker whose
    /// `clone` releases the active reader (waking this writer) and whose `drop`
    /// then panics, both `woken_writers` and `writers` must unwind cleanly.
    #[test]
    fn panicking_prepared_waker_drop_after_waking_parked_writer_unwinds_cleanly() {
        use alloc::sync::Arc;
        use core::{
            cell::Cell,
            pin::pin,
            sync::atomic::{AtomicBool, Ordering},
            task::{RawWaker, RawWakerVTable},
        };
        use std::panic::{self, AssertUnwindSafe};

        type ReleaseHook = (unsafe fn(*mut ()), *mut ());

        std::thread_local! {
            static ON_CLONE: Cell<Option<ReleaseHook>> = const { Cell::new(None) };
        }

        /// Drops a stack-resident `RefCell<Option<RwLockReadGuard<'_, u32>>>`.
        ///
        /// # Safety
        /// `slot` must point to a live `RefCell<Option<RwLockReadGuard<'_, u32>>>`
        /// on the test thread's stack while `ON_CLONE` is active.
        unsafe fn release_read_guard(slot: *mut ()) {
            let slot = &*(slot as *const RefCell<Option<RwLockReadGuard<'_, u32>>>);
            drop(slot.borrow_mut().take());
        }

        /// Clones the thread-safe `Arc<AtomicBool>` waker state and fires the
        /// scoped thread-local release hook on the test thread.
        ///
        /// # Safety
        /// `ptr` must originate from `Arc::into_raw` for `AtomicBool` and
        /// remain live for the duration of the `RawWaker`.
        unsafe fn raw_clone(ptr: *const ()) -> RawWaker {
            let flag = ptr as *const AtomicBool;
            Arc::increment_strong_count(flag);
            let hook = ON_CLONE.try_with(Cell::take).ok().flatten();
            if let Some((f, arg)) = hook {
                f(arg);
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

        /// Releases one strong `Arc<AtomicBool>` reference and panics once on
        /// the cloned prepared waker's drop.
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
        /// counting contracts via `Arc<AtomicBool>` and `thread_local!`.
        fn make_waker(flag: Arc<AtomicBool>) -> Waker {
            unsafe { Waker::from_raw(RawWaker::new(Arc::into_raw(flag).cast(), &VTABLE)) }
        }

        let rw = RwLock::new(42u32);
        let read_slot = RefCell::new(Some(rw.try_read().unwrap()));
        let mut trailing_reader = pin!(rw.read());
        let (trailing_flag, trailing_waker) = flagged_waker();

        let _clear = scopeguard::guard((), |()| {
            let _ = ON_CLONE.try_with(Cell::take);
        });
        let waker = make_waker(Arc::new(AtomicBool::new(false)));
        let res = panic::catch_unwind(AssertUnwindSafe(|| {
            let mut parked_writer = pin!(rw.write());
            assert!(parked_writer
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
            assert!(trailing_reader
                .as_mut()
                .poll(&mut Context::from_waker(&trailing_waker))
                .is_pending());
            assert_counts(&rw, 1, 0, 0);

            ON_CLONE.with(|slot| {
                slot.set(Some((
                    release_read_guard,
                    (&read_slot as *const RefCell<Option<RwLockReadGuard<'_, u32>>>) as *mut (),
                )));
            });
            let mut cx = Context::from_waker(&waker);
            let _ = parked_writer.as_mut().poll(&mut cx);
        }));
        assert!(res.is_err());
        assert!(was_woken(&trailing_flag));
        assert_counts(&rw, 0, 0, 1);

        let Poll::Ready(Ok(guard)) = trailing_reader
            .as_mut()
            .poll(&mut Context::from_waker(&trailing_waker))
        else {
            panic!("trailing reader must acquire after rollback");
        };
        assert_eq!(*guard, 42);
        drop(guard);
        assert_counts(&rw, 0, 0, 0);
    }

    /// Cancelling a parked writer whose own waker panics on final drop while
    /// waking trailing readers whose waker panics on wake must keep both in a
    /// single panic boundary: every trailing reader is still woken and at most
    /// one panic escapes instead of double-panic aborting.
    #[cfg(feature = "std")]
    #[test]
    fn cancelled_writer_waker_drop_and_handoff_wake_share_one_panic_boundary() {
        use alloc::sync::Arc;
        use core::{
            pin::pin,
            sync::atomic::{AtomicBool, Ordering},
        };
        use std::panic::{self, AssertUnwindSafe};

        struct PanicOnDropWaker(Arc<AtomicBool>);

        impl Drop for PanicOnDropWaker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
                panic!("writer waker drop panic");
            }
        }

        impl std::task::Wake for PanicOnDropWaker {
            fn wake(self: Arc<Self>) {
                unreachable!("cancelled writer should not be woken");
            }
        }

        struct PanicOnWakeWaker(Arc<AtomicBool>);

        impl std::task::Wake for PanicOnWakeWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
                panic!("reader wake panic");
            }
        }

        let rw = RwLock::new(7u32);
        let r0 = rw.try_read().unwrap();
        let writer_dropped = Arc::new(AtomicBool::new(false));
        let r1_woken = Arc::new(AtomicBool::new(false));
        let (r2_flag, r2_waker) = flagged_waker();

        let mut r1 = pin!(rw.read());
        let mut r2 = pin!(rw.read());

        let res = panic::catch_unwind(AssertUnwindSafe(|| {
            let mut w = pin!(rw.write());
            {
                let writer_waker = Waker::from(Arc::new(PanicOnDropWaker(writer_dropped.clone())));
                assert!(w
                    .as_mut()
                    .poll(&mut Context::from_waker(&writer_waker))
                    .is_pending());
            }
            let r1_waker = Waker::from(Arc::new(PanicOnWakeWaker(r1_woken.clone())));
            assert!(r1
                .as_mut()
                .poll(&mut Context::from_waker(&r1_waker))
                .is_pending());
            assert!(r2
                .as_mut()
                .poll(&mut Context::from_waker(&r2_waker))
                .is_pending());
            assert_counts(&rw, 1, 0, 0);
            assert!(!writer_dropped.load(Ordering::Relaxed));
        }));

        assert!(res.is_err());
        assert!(writer_dropped.load(Ordering::Relaxed));
        assert!(r1_woken.load(Ordering::Relaxed));
        assert!(was_woken(&r2_flag));
        assert_counts(&rw, 0, 0, 2);

        let Poll::Ready(Ok(g1)) = r1.as_mut().poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("first trailing reader must acquire");
        };
        let Poll::Ready(Ok(g2)) = r2.as_mut().poll(&mut Context::from_waker(&r2_waker)) else {
            panic!("second trailing reader must acquire");
        };
        assert_eq!((*g1, *g2), (7, 7));
        drop((r0, g1, g2));
        assert_counts(&rw, 0, 0, 0);
    }

    /// Dropping a parked writer during an outer unwind must still wake trailing
    /// readers and suppress panics from both the cancelled writer's waker drop
    /// and the woken readers' wakers so the outer panic remains catchable.
    #[cfg(feature = "std")]
    #[test]
    fn cancelled_writer_handoff_during_outer_unwind_does_not_abort() {
        use alloc::sync::Arc;
        use core::{
            pin::pin,
            sync::atomic::{AtomicBool, Ordering},
        };
        use std::panic::{self, AssertUnwindSafe};

        struct PanicOnDropWaker(Arc<AtomicBool>);

        impl Drop for PanicOnDropWaker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
                panic!("writer waker drop panic during unwind");
            }
        }

        impl std::task::Wake for PanicOnDropWaker {
            fn wake(self: Arc<Self>) {
                unreachable!("cancelled writer should not be woken");
            }
        }

        struct PanicOnWakeWaker(Arc<AtomicBool>);

        impl std::task::Wake for PanicOnWakeWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
                panic!("reader wake panic during unwind");
            }
        }

        let rw = RwLock::new(9u32);
        let r0 = rw.try_read().unwrap();
        let writer_dropped = Arc::new(AtomicBool::new(false));
        let r1_woken = Arc::new(AtomicBool::new(false));
        let (r2_flag, r2_waker) = flagged_waker();

        let mut r1 = pin!(rw.read());
        let mut r2 = pin!(rw.read());

        let res = panic::catch_unwind(AssertUnwindSafe(|| {
            let mut w = pin!(rw.write());
            {
                let writer_waker = Waker::from(Arc::new(PanicOnDropWaker(writer_dropped.clone())));
                assert!(w
                    .as_mut()
                    .poll(&mut Context::from_waker(&writer_waker))
                    .is_pending());
            }
            let r1_waker = Waker::from(Arc::new(PanicOnWakeWaker(r1_woken.clone())));
            assert!(r1
                .as_mut()
                .poll(&mut Context::from_waker(&r1_waker))
                .is_pending());
            assert!(r2
                .as_mut()
                .poll(&mut Context::from_waker(&r2_waker))
                .is_pending());
            assert!(!writer_dropped.load(Ordering::Relaxed));
            panic!("outer panic");
        }));

        let payload = res.expect_err("outer panic must remain catchable");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"outer panic"));
        assert!(writer_dropped.load(Ordering::Relaxed));
        assert!(r1_woken.load(Ordering::Relaxed));
        assert!(was_woken(&r2_flag));
        assert_counts(&rw, 0, 0, 2);

        let Poll::Ready(Ok(g1)) = r1.as_mut().poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("first trailing reader must acquire after outer unwind");
        };
        let Poll::Ready(Ok(g2)) = r2.as_mut().poll(&mut Context::from_waker(&r2_waker)) else {
            panic!("second trailing reader must acquire after outer unwind");
        };
        assert_eq!((*g1, *g2), (9, 9));
        drop((r0, g1, g2));
        assert_counts(&rw, 0, 0, 0);
    }
}
