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

    /// Takes a waiter that is still waiting out of the queue.
    ///
    /// # Safety
    ///
    /// `node` only ever parks in its own `RwLock`'s wait queue, so cancelling
    /// it from `rw.waiters_queue` satisfies [`WaitQueue::cancel`].
    fn remove_from_waiting_queue(node: Pin<&WaitNode<WaiterKind>>, rw: &mut State) {
        unsafe { rw.waiters_queue.cancel(node) };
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
            let attempt = match pinned_node.tag() {
                WaiterKind::Writer => rw.try_write(),
                WaiterKind::Reader => rw.try_read(),
            };
            match attempt {
                Err(err) => {
                    pinned_node.take_woken();
                    Self::remove_from_waiting_queue(pinned_node, &mut rw);
                    drop(rw);
                    drop(prepared);
                    return Poll::Ready(Err(err));
                }
                Ok(true) => {
                    pinned_node.take_woken();
                    Self::remove_from_waiting_queue(pinned_node, &mut rw);
                    drop(rw);
                    drop(prepared);
                    return Poll::Ready(Ok(()));
                }
                Ok(false) => {
                    if let Some(waker) = prepared.take() {
                        let was_woken = pinned_node.take_woken();
                        let displaced = rw.waiters_queue.park_with(pinned_node, waker);
                        if was_woken {
                            let wakers = RwLock::<T>::wake_up_fibers(&mut rw);
                            drop(rw);
                            drop(displaced);
                            wake_all(wakers);
                        } else {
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

#[pinned_drop]
impl<T> PinnedDrop for Waiter<'_, T> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if this.node.is_woken() {
            let mut state = this.rw.state.borrow_mut();
            if !state.closed {
                let wakers = RwLock::<T>::wake_up_fibers(&mut state);
                drop(state);
                wake_all(wakers);
            }
        } else if this.node.is_parked() {
            Waiter::<T>::remove_from_waiting_queue(
                this.node.as_ref(),
                &mut this.rw.state.borrow_mut(),
            )
        }
    }
}

impl State {
    fn new() -> Self {
        State {
            writers: 0,
            readers: 0,
            closed: false,
            waiters_queue: WaitQueue::new(),
        }
    }

    fn try_read(&mut self) -> LockResult<bool> {
        if self.closed {
            return Err(LockError::Closed);
        }

        debug_assert!(!(self.readers > 0 && self.writers > 0));

        if self.writers == 0 {
            self.readers += 1;
            return Ok(true);
        }

        Ok(false)
    }

    fn try_write(&mut self) -> LockResult<bool> {
        if self.closed {
            return Err(LockError::Closed);
        }

        debug_assert!(!(self.readers > 0 && self.writers > 0));

        if self.readers == 0 && self.writers == 0 {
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

    /// Locks this `RwLock` with shared read access, suspending until granted.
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
        state.waiters_queue.dismiss_all(&mut wakers);
        drop(state);
        wake_all(wakers);
        Ok(())
    }

    /// Consumes this lock, returning the underlying data.
    ///
    /// Taking `self` by value statically excludes any live guard or waiter,
    /// including guards that were leaked with [`core::mem::forget`], so this
    /// clears any retained lock count without panicking.
    pub fn into_inner(mut self) -> LockResult<T> {
        let state = self.state.get_mut();
        if state.closed {
            return Err(LockError::Closed);
        }
        state.readers = 0;
        state.writers = 0;
        state.closed = true;
        debug_assert!(state.waiters_queue.is_empty());

        let value = self
            .value
            .get_mut()
            .take()
            .expect("value is present until into_inner consumes it");
        Ok(value)
    }

    /// Unlinks the waiters to wake and returns their wakers, to be woken once
    /// the state is no longer borrowed: a waker can then neither leave its
    /// waiter linked nor find the lock borrowed.
    ///
    /// Waiters are woken in the order they asked for the lock. With the lock
    /// free, that is every reader up to the first writer and that writer.
    /// With readers holding it, only the readers before the first writer.
    /// With a writer holding it, nobody.
    #[must_use = "the waiters are unlinked but not woken until these are called"]
    fn wake_up_fibers(rw: &mut State) -> Wakers {
        let mut wakers = Wakers::new();
        if rw.waiters_queue.is_empty() || rw.writers > 0 {
            return wakers;
        }
        if rw.readers == 0 {
            Self::wake_up_readers_and_first_writer(rw, &mut wakers);
        } else {
            Self::wake_up_all_readers_till_first_writer(rw, &mut wakers);
        }
        wakers
    }

    fn wake_up_all_readers_till_first_writer(rw: &mut State, wakers: &mut Wakers) {
        rw.waiters_queue.wake_while(
            |kind| match kind {
                WaiterKind::Reader => Pick::Wake,
                WaiterKind::Writer => Pick::Stop,
            },
            wakers,
        );
    }

    fn wake_up_readers_and_first_writer(rw: &mut State, wakers: &mut Wakers) {
        let mut writer_woken = false;
        rw.waiters_queue.wake_while(
            |kind| {
                if writer_woken {
                    return Pick::Stop;
                }
                writer_woken = *kind == WaiterKind::Writer;
                Pick::Wake
            },
            wakers,
        );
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
    /// Marks the lock closed on drop without panicking if a guard was leaked
    /// via [`core::mem::forget`]; `&mut self` statically guarantees no guard or
    /// waiter can access the lock afterward.
    fn drop(&mut self) {
        let state = self.state.get_mut();
        state.readers = 0;
        state.writers = 0;
        state.closed = true;
        assert!(state.waiters_queue.is_empty());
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
}
