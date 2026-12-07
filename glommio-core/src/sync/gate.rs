//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! Single-core graceful-shutdown gate requiring only `core` and `alloc`.

use crate::{
    error::GateError,
    sync::wait_queue::{wake_all, WaitNode, WaitQueue, Wakers},
};
use alloc::rc::Rc;
use core::{
    cell::{Cell, RefCell},
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use pin_project_lite::pin_project;

#[derive(Debug)]
enum State {
    Closing(WaitQueue),
    Closed,
    Open,
}

/// A visitor pass acquired when entering a [`Gate`], which must be released
/// before the gate finishes closing.
#[derive(Debug)]
pub struct Pass {
    gate: Rc<GateInner>,
}

impl Pass {
    /// Attempts to retrieve a new pass from the same gate, honoring any
    /// request on the gate to close.
    pub fn try_clone(&self) -> Result<Self, GateError> {
        self.gate.enter().map(|()| Self {
            gate: self.gate.clone(),
        })
    }

    /// Forcibly creates a new pass even if a closure was requested.
    pub fn clone_ignoring_gate_closure(&self) -> Self {
        let cloned = Self {
            gate: self.gate.clone(),
        };
        cloned.gate.force_increment();
        cloned
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        self.gate.leave()
    }
}

/// Facility to achieve graceful shutdown by waiting for dependent tasks holding
/// [`Pass`]es to complete.
#[derive(Clone, Debug)]
pub struct Gate {
    inner: Rc<GateInner>,
}

impl Gate {
    /// Creates a new open [`Gate`].
    pub fn new() -> Self {
        Self {
            inner: Rc::new(GateInner {
                count: Cell::new(0),
                state: RefCell::new(State::Open),
            }),
        }
    }

    /// Acquires a visitor pass that will delay gate closure until dropped.
    pub fn enter(&self) -> Result<Pass, GateError> {
        self.inner.enter()?;
        Ok(Pass {
            gate: self.inner.clone(),
        })
    }

    /// Closes the gate eagerly and returns a future that resolves once all
    /// outstanding [`Pass`]es have been dropped.
    ///
    /// After this method returns, [`Self::is_open`] is immediately `false` even
    /// if the returned future is never polled.
    pub fn close(&self) -> impl Future<Output = Result<(), GateError>> {
        self.inner.close()
    }

    /// Whether the gate is open.
    pub fn is_open(&self) -> bool {
        self.inner.is_open()
    }

    /// Whether [`Self::close`] has been called and all passes have been
    /// released.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Returns the number of passes currently held.
    pub fn passes(&self) -> usize {
        self.inner.count.get()
    }
}

impl Default for Gate {
    /// An open gate with no passes, the same as [`Gate::new`].
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
enum CloseFutureState {
    Waiting(Rc<GateInner>),
    ImmediateOk,
    AlreadyClosed,
}

pin_project! {
    #[derive(Debug)]
    #[project = CloseFutureProj]
    struct CloseFuture {
        #[pin]
        node: WaitNode,
        state: CloseFutureState,
    }

    impl PinnedDrop for CloseFuture {
        /// Takes a waiting closer out of its gate's queue if it is dropped
        /// before the gate finishes closing.
        ///
        /// # Safety
        ///
        /// `node` only ever parks in its own `gate.state`'s `State::Closing`
        /// queue, so cancelling it from `waiters` satisfies [`WaitQueue::cancel`].
        fn drop(this: Pin<&mut Self>) {
            let this = this.project();
            let node = this.node.as_ref();
            if !node.is_parked() {
                return;
            }
            if let CloseFutureState::Waiting(gate) = this.state {
                let mut state = gate.state.borrow_mut();
                if let State::Closing(waiters) = &mut *state {
                    unsafe { waiters.cancel(node) };
                }
            }
        }
    }
}

impl CloseFuture {
    fn waiting(gate: Rc<GateInner>) -> Self {
        Self {
            node: WaitNode::new(()),
            state: CloseFutureState::Waiting(gate),
        }
    }

    fn immediate_ok() -> Self {
        Self {
            node: WaitNode::new(()),
            state: CloseFutureState::ImmediateOk,
        }
    }

    fn already_closed() -> Self {
        Self {
            node: WaitNode::new(()),
            state: CloseFutureState::AlreadyClosed,
        }
    }
}

impl Future for CloseFuture {
    type Output = Result<(), GateError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let node = this.node.as_ref();
        match this.state {
            CloseFutureState::ImmediateOk => Poll::Ready(Ok(())),
            CloseFutureState::AlreadyClosed => Poll::Ready(Err(GateError::Closed)),
            CloseFutureState::Waiting(gate) => {
                let mut prepared: Option<Waker> = None;
                loop {
                    let mut state = gate.state.borrow_mut();
                    match &mut *state {
                        State::Closing(waiters) => {
                            if let Some(waker) = prepared.take() {
                                let displaced = waiters.park_with(node, waker);
                                drop(state);
                                drop(displaced);
                                return Poll::Pending;
                            }
                            if node.is_parked() && node.will_wake(cx.waker()) {
                                return Poll::Pending;
                            }
                            drop(state);
                            prepared = Some(cx.waker().clone());
                        }
                        State::Closed => {
                            debug_assert!(!node.is_parked());
                            drop(state);
                            drop(prepared);
                            *this.state = CloseFutureState::ImmediateOk;
                            return Poll::Ready(Ok(()));
                        }
                        State::Open => unreachable!("a closing gate never reopens"),
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
struct GateInner {
    count: Cell<usize>,
    state: RefCell<State>,
}

impl GateInner {
    fn try_enter(&self) -> bool {
        let open = self.is_open();
        if open {
            self.count.set(self.count.get() + 1);
        }
        open
    }

    fn force_increment(&self) {
        self.count.set(self.count.get() + 1);
    }

    fn enter(&self) -> Result<(), GateError> {
        if !self.try_enter() {
            Err(GateError::Closed)
        } else {
            Ok(())
        }
    }

    fn leave(&self) {
        self.count.set(self.count.get() - 1);
        if self.count.get() == 0 && !self.is_open() {
            self.notify_closed()
        }
    }

    fn close(self: &Rc<Self>) -> CloseFuture {
        let mut state = self.state.borrow_mut();
        match &*state {
            State::Open => {
                if self.count.get() != 0 {
                    *state = State::Closing(WaitQueue::new());
                    CloseFuture::waiting(Rc::clone(self))
                } else {
                    *state = State::Closed;
                    CloseFuture::immediate_ok()
                }
            }
            State::Closing(_) => {
                debug_assert!(
                    self.count.get() != 0,
                    "If count is 0 then the state should have been marked as closed"
                );
                CloseFuture::waiting(Rc::clone(self))
            }
            State::Closed => CloseFuture::already_closed(),
        }
    }

    fn is_open(&self) -> bool {
        matches!(*self.state.borrow(), State::Open)
    }

    fn is_closed(&self) -> bool {
        matches!(*self.state.borrow(), State::Closed)
    }

    fn notify_closed(&self) {
        let mut wakers = Wakers::new();
        if let State::Closing(mut waiters) = self.state.replace(State::Closed) {
            waiters.dismiss_all(&mut wakers);
        } else {
            unreachable!("It should not happen!");
        }
        wake_all(wakers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;
    use core::task::Waker;

    #[test]
    fn a_dropped_close_future_leaves_no_waiter_behind() {
        let gate = Gate::new();
        let pass = gate.enter().unwrap();
        let mut cx = Context::from_waker(Waker::noop());

        for _ in 0..16 {
            let mut closing = Box::pin(gate.close());
            assert!(closing.as_mut().poll(&mut cx).is_pending());
            drop(closing);
            assert!(
                matches!(&*gate.inner.state.borrow(), State::Closing(waiters) if waiters.is_empty()),
                "a dropped close future remained queued"
            );
        }

        let mut closing = Box::pin(gate.close());
        assert!(closing.as_mut().poll(&mut cx).is_pending());
        drop(pass);
        assert!(matches!(
            closing.as_mut().poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
    }

    /// Guards against a custom `Waker::clone` dropping the last `Pass` while a
    /// close future is parking. Cloning outside the `RefCell` borrow lets
    /// `leave()` close the gate cleanly and lets `CloseFuture::poll` complete
    /// immediately on re-check.
    ///
    /// # Safety
    ///
    /// The custom `RawWakerVTable` only operates on a null data pointer and
    /// thread-local `RefCell` state, never dereferencing the raw pointer.
    #[test]
    fn waker_clone_dropping_last_pass_completes_close_future() {
        use core::task::{RawWaker, RawWakerVTable};

        std::thread_local! {
            static HELD_PASS: RefCell<Option<Pass>> = const { RefCell::new(None) };
        }

        fn raw_clone(_: *const ()) -> RawWaker {
            HELD_PASS.with(|slot| drop(slot.borrow_mut().take()));
            RawWaker::new(core::ptr::null(), &VTABLE)
        }
        fn raw_noop(_: *const ()) {}

        static VTABLE: RawWakerVTable =
            RawWakerVTable::new(raw_clone, raw_noop, raw_noop, raw_noop);

        let gate = Gate::new();
        let pass = gate.enter().unwrap();
        let mut closing = Box::pin(gate.close());

        HELD_PASS.with(|slot| *slot.borrow_mut() = Some(pass));
        let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(
            closing.as_mut().poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
        assert!(gate.is_closed());
    }

    /// Guards against a panicking closer waker stranding a second waiting
    /// closer in both `std` and `no_std` unwind builds.
    #[cfg(panic = "unwind")]
    #[test]
    fn panicking_closer_waker_still_wakes_second_closer() {
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicBool, Ordering};
        use std::{
            panic::{self, AssertUnwindSafe},
            task::Wake,
        };

        struct PanickingWaker;
        impl Wake for PanickingWaker {
            fn wake(self: Arc<Self>) {
                panic!("closer waker panicked");
            }
        }

        struct FlagWaker(AtomicBool);
        impl Wake for FlagWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let gate = Gate::new();
        let pass = gate.enter().unwrap();
        let mut first = Box::pin(gate.close());
        let mut second = Box::pin(gate.close());

        let panics = Waker::from(Arc::new(PanickingWaker));
        let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let second_waker = Waker::from(flag.clone());

        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(&panics))
            .is_pending());
        assert!(second
            .as_mut()
            .poll(&mut Context::from_waker(&second_waker))
            .is_pending());

        let res = panic::catch_unwind(AssertUnwindSafe(|| drop(pass)));
        assert!(res.is_err());
        assert!(gate.is_closed());
        assert!(
            flag.0.load(Ordering::Relaxed),
            "second closer must still be woken after first closer waker panics"
        );
        assert!(matches!(
            second
                .as_mut()
                .poll(&mut Context::from_waker(&second_waker)),
            Poll::Ready(Ok(()))
        ));
    }
}
