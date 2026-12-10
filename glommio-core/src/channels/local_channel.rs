//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Single-core intra-executor async channel requiring only `core` and `alloc`.

use crate::{
    channels::{ChannelCapacity, TryRecvError},
    error::SendError,
    sync::wait_queue::{wake_each, WaitNode, WaitQueue},
};
use alloc::{boxed::Box, collections::VecDeque, rc::Rc};
use core::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use futures_lite::stream::Stream;
use pin_project::{pin_project, pinned_drop};

/// Send endpoint to a `local_channel`.
#[derive(Debug)]
pub struct LocalSender<T> {
    channel: LocalChannel<T>,
}

/// Receive endpoint to a `local_channel`.
#[derive(Debug)]
pub struct LocalReceiver<T> {
    channel: LocalChannel<T>,
}

#[derive(Debug, Eq, PartialEq, Copy, Clone)]
enum WaiterKind {
    Sender,
    Receiver,
}

/// A waiter's place in one of the channel's two queues. Which of the two is
/// settled when the waiter is made, so it only ever parks in that one.
type WaiterNode = WaitNode<WaiterKind>;
type Waiters = WaitQueue<WaiterKind>;

#[pin_project(PinnedDrop)]
#[derive(Debug)]
struct Waiter<'a, T, F> {
    #[pin]
    node: WaiterNode,
    channel: &'a LocalChannel<T>,
    poll_fn: F,
}

#[derive(Debug)]
enum PollResult<T> {
    Pending,
    Ready(T),
}

impl<'a, T, F, R> Waiter<'a, T, F>
where
    F: FnMut() -> PollResult<R>,
{
    fn new(kind: WaiterKind, poll_fn: F, channel: &'a LocalChannel<T>) -> Self {
        Waiter {
            poll_fn,
            channel,
            node: WaitNode::new(kind),
        }
    }
}

impl<T, F, R> Future for Waiter<'_, T, F>
where
    F: FnMut() -> PollResult<R>,
{
    type Output = R;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let pinned_node = this.node.as_ref();
        let mut prepared: Option<Waker> = None;

        loop {
            match (this.poll_fn)() {
                PollResult::Pending => {
                    if let Some(waker) = prepared.take() {
                        pinned_node.take_woken();
                        let displaced =
                            register_into_waiting_queue(pinned_node, &this.channel.state, waker);
                        drop(displaced);
                        return Poll::Pending;
                    }
                    if pinned_node.is_parked() && pinned_node.will_wake(cx.waker()) {
                        debug_assert!(!pinned_node.is_woken());
                        return Poll::Pending;
                    }
                    prepared = Some(cx.waker().clone());
                }
                PollResult::Ready(result) => {
                    let was_woken = pinned_node.take_woken();
                    remove_from_the_waiting_queue(pinned_node, &this.channel.state);
                    let stale = pinned_node.take_waker();
                    if stale.is_some() || prepared.is_some() {
                        let kind = *pinned_node.tag();
                        let pass_on = was_woken.then(|| {
                            scopeguard::guard((), |()| {
                                let mut waker =
                                    this.channel.state.borrow_mut().pass_on_wakeup(kind);
                                wake_each(|| waker.take());
                            })
                        });
                        drop(stale);
                        drop(prepared);
                        if let Some(guard) = pass_on {
                            scopeguard::ScopeGuard::into_inner(guard);
                        }
                    }
                    return Poll::Ready(result);
                }
            }
        }
    }
}

/// Parks a waiter in the queue of its kind using a pre-cloned waker. The waker
/// it held before, if any, comes back to be dropped once the state is no longer
/// borrowed.
#[must_use = "drop the displaced waker once the state is no longer borrowed"]
fn register_into_waiting_queue<T>(
    node: Pin<&WaiterNode>,
    state: &RefCell<State<T>>,
    waker: Waker,
) -> Option<Waker> {
    state
        .borrow_mut()
        .waiters(*node.tag())
        .as_mut()
        .expect("There should be an active instance of that part of the channel")
        .park_with(node, waker)
}

/// Takes a waiter that is still waiting out of its queue, and leaves the
/// state alone if it is not waiting.
///
/// # Safety
///
/// `node` only ever parks in the channel queue matching `*node.tag()`, so
/// cancelling it from that queue satisfies [`WaitQueue::cancel`].
fn remove_from_the_waiting_queue<T>(node: Pin<&WaiterNode>, state: &RefCell<State<T>>) {
    if !node.is_parked() {
        return;
    }

    let mut state = state.borrow_mut();
    let waiters = state
        .waiters(*node.tag())
        .as_mut()
        .expect("There should be an active instance of that part of the channel");
    unsafe { waiters.cancel(node) };
}

#[pinned_drop]
impl<T, F> PinnedDrop for Waiter<'_, T, F> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if this.node.is_woken() {
            let kind = *this.node.tag();
            let mut waker = this.channel.state.borrow_mut().pass_on_wakeup(kind);
            wake_each(|| waker.take());
        } else {
            remove_from_the_waiting_queue(this.node.as_ref(), &this.channel.state);
        }
    }
}

#[derive(Debug)]
struct State<T> {
    capacity: ChannelCapacity,
    channel: VecDeque<T>,
    recv_waiters: Option<Waiters>,
    send_waiters: Option<Waiters>,
}

impl<T> State<T> {
    fn waiters(&mut self, kind: WaiterKind) -> &mut Option<Waiters> {
        match kind {
            WaiterKind::Sender => &mut self.send_waiters,
            WaiterKind::Receiver => &mut self.recv_waiters,
        }
    }

    fn push(&mut self, item: T) -> Result<Option<Waker>, SendError<T>> {
        if self.recv_waiters.is_none() {
            Err(SendError::Closed(item))
        } else if self.is_full() {
            Err(SendError::WouldBlock(item))
        } else {
            self.channel.push_back(item);
            Ok(wake_first(&mut self.recv_waiters))
        }
    }

    /// Hands a wakeup that a dropped waiter received on to the next waiter
    /// of the same kind, if what it was woken for is still there.
    fn pass_on_wakeup(&mut self, kind: WaiterKind) -> Option<Waker> {
        match kind {
            WaiterKind::Sender if !self.is_full() => wake_first(&mut self.send_waiters),
            WaiterKind::Receiver if !self.channel.is_empty() => wake_first(&mut self.recv_waiters),
            _ => None,
        }
    }

    fn is_full(&self) -> bool {
        match self.capacity {
            ChannelCapacity::Unbounded => false,
            ChannelCapacity::Bounded(x) => self.channel.len() >= x,
        }
    }

    /// Ready once there is room, or once the receiver is gone and the send
    /// can only fail.
    fn wait_for_room(&mut self) -> PollResult<()> {
        if !self.is_full() || self.recv_waiters.is_none() {
            PollResult::Ready(())
        } else {
            PollResult::Pending
        }
    }

    fn recv_one(&mut self) -> PollResult<Option<(T, DeferredWake)>> {
        match self.channel.pop_front() {
            Some(item) => PollResult::Ready(Some((
                item,
                DeferredWake(wake_first(&mut self.send_waiters)),
            ))),
            None => {
                if self.send_waiters.is_some() {
                    PollResult::Pending
                } else {
                    PollResult::Ready(None)
                }
            }
        }
    }
}

/// Ensures a dequeued sender waker is still woken if an intermediate waker
/// drop unwinds before the receiver invokes it.
struct DeferredWake(Option<Waker>);

impl DeferredWake {
    fn wake(mut self) {
        if let Some(waker) = self.0.take() {
            waker.wake();
        }
    }
}

impl Drop for DeferredWake {
    fn drop(&mut self) {
        let mut waker = self.0.take();
        wake_each(|| waker.take());
    }
}

#[derive(Debug)]
struct LocalChannel<T> {
    state: Rc<RefCell<State<T>>>,
}

impl<T> Clone for LocalChannel<T> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
        }
    }
}

impl<T> Drop for LocalChannel<T> {
    fn drop(&mut self) {
        assert!(
            self.state.borrow().recv_waiters.is_none()
                || self
                    .state
                    .borrow()
                    .recv_waiters
                    .as_ref()
                    .unwrap()
                    .is_empty()
        );
        assert!(
            self.state.borrow().send_waiters.is_none()
                || self
                    .state
                    .borrow()
                    .send_waiters
                    .as_ref()
                    .unwrap()
                    .is_empty()
        );
    }
}

impl<T> LocalChannel<T> {
    #[allow(clippy::new_ret_no_self)]
    fn new(capacity: ChannelCapacity) -> (LocalSender<T>, LocalReceiver<T>) {
        let channel = match capacity {
            ChannelCapacity::Unbounded => VecDeque::new(),
            ChannelCapacity::Bounded(x) => VecDeque::with_capacity(x),
        };

        let channel = LocalChannel {
            state: Rc::new(RefCell::new(State {
                capacity,
                channel,
                send_waiters: Some(WaitQueue::new()),
                recv_waiters: Some(WaitQueue::new()),
            })),
        };

        (
            LocalSender {
                channel: channel.clone(),
            },
            LocalReceiver { channel },
        )
    }
}

/// Creates a new `local_channel` with unbounded capacity.
pub fn new_unbounded<T>() -> (LocalSender<T>, LocalReceiver<T>) {
    LocalChannel::new(ChannelCapacity::Unbounded)
}

/// Creates a new `local_channel` with capacity limited to `size` (clamped to
/// at least 1).
pub fn new_bounded<T>(size: usize) -> (LocalSender<T>, LocalReceiver<T>) {
    LocalChannel::new(ChannelCapacity::Bounded(size.max(1)))
}

#[allow(clippy::len_without_is_empty)]
impl<T> LocalSender<T> {
    /// Sends data into this channel without waiting.
    pub fn try_send(&self, item: T) -> Result<(), SendError<T>> {
        let waker = self.channel.state.borrow_mut().push(item)?;
        if let Some(w) = waker {
            w.wake();
        }
        Ok(())
    }

    /// Sends data into this channel once room is available.
    pub async fn send(&self, mut item: T) -> Result<(), SendError<T>> {
        loop {
            Waiter::new(WaiterKind::Sender, || self.wait_for_room(), &self.channel).await;
            match self.try_send(item) {
                Err(SendError::WouldBlock(returned)) => item = returned,
                result => return result,
            }
        }
    }

    /// Checks whether a bounded channel has reached capacity.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.channel.state.borrow().is_full()
    }

    /// Returns the number of items still queued in this channel.
    #[inline]
    pub fn len(&self) -> usize {
        self.channel.state.borrow().channel.len()
    }

    /// Queries room availability while ensuring the borrow drops before
    /// returning `PollResult::Pending`.
    fn wait_for_room(&self) -> PollResult<()> {
        self.channel.state.borrow_mut().wait_for_room()
    }
}

/// Unlinks the first waiter, marks it woken and returns its waker.
fn wake_first(ws: &mut Option<Waiters>) -> Option<Waker> {
    ws.as_mut()?.wake_first()
}

/// Wakes every waiter in the list `waiters` picks out of the state, one at a
/// time. Each is unlinked before it is woken, and woken only once the state
/// is no longer borrowed, so a waker that polls its future on the spot finds
/// the channel usable and its waiter out of the list.
///
/// Delegates to [`wake_each`] so a panicking waker neither stops the drain nor
/// aborts the process when called while already unwinding.
fn wake_up_all<T>(state: &RefCell<State<T>>, waiters: fn(&mut State<T>) -> &mut Option<Waiters>) {
    wake_each(|| loop {
        let mut state = state.borrow_mut();
        match waiters(&mut state).as_mut() {
            Some(waiters) if !waiters.is_empty() => {
                if let Some(waker) = waiters.dismiss_first() {
                    return Some(waker);
                }
            }
            _ => return None,
        }
    });
}

impl<T> Drop for LocalSender<T> {
    fn drop(&mut self) {
        self.channel.state.borrow_mut().send_waiters.take();
        wake_up_all(&self.channel.state, |state| &mut state.recv_waiters);
    }
}

impl<T> Drop for LocalReceiver<T> {
    fn drop(&mut self) {
        self.channel.state.borrow_mut().recv_waiters.take();
        wake_up_all(&self.channel.state, |state| &mut state.send_waiters);
    }
}

struct ChannelStream<'a, T> {
    channel: &'a LocalChannel<T>,
    /// Heap-pinned so `ChannelStream` remains `Unpin` for ergonomic `StreamExt`
    /// usage without forcing callers to pin the stream explicitly.
    node: Pin<Box<WaiterNode>>,
}

impl<'a, T> ChannelStream<'a, T> {
    fn new(channel: &'a LocalChannel<T>) -> Self {
        ChannelStream {
            channel,
            node: Box::pin(WaitNode::new(WaiterKind::Receiver)),
        }
    }
}

impl<T> Stream for ChannelStream<'_, T> {
    type Item = T;

    #[inline]
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let mut prepared: Option<Waker> = None;

        loop {
            let result = this.channel.state.borrow_mut().recv_one();
            match result {
                PollResult::Pending => {
                    if let Some(waker) = prepared.take() {
                        this.node.take_woken();
                        let displaced = register_into_waiting_queue(
                            this.node.as_ref(),
                            &this.channel.state,
                            waker,
                        );
                        drop(displaced);
                        return Poll::Pending;
                    }
                    if this.node.is_parked() && this.node.will_wake(cx.waker()) {
                        debug_assert!(!this.node.is_woken());
                        return Poll::Pending;
                    }
                    prepared = Some(cx.waker().clone());
                }
                PollResult::Ready(result) => {
                    let was_woken = this.node.take_woken();
                    remove_from_the_waiting_queue(this.node.as_ref(), &this.channel.state);
                    let stale = this.node.take_waker();
                    if stale.is_some() || prepared.is_some() {
                        let pass_on = was_woken.then(|| {
                            scopeguard::guard((), |()| {
                                let mut waker = this
                                    .channel
                                    .state
                                    .borrow_mut()
                                    .pass_on_wakeup(WaiterKind::Receiver);
                                wake_each(|| waker.take());
                            })
                        });
                        drop(stale);
                        drop(prepared);
                        if let Some(guard) = pass_on {
                            scopeguard::ScopeGuard::into_inner(guard);
                        }
                    }

                    return Poll::Ready(result.map(|(ret, mw)| {
                        mw.wake();
                        ret
                    }));
                }
            }
        }
    }
}

impl<T> Drop for ChannelStream<'_, T> {
    fn drop(&mut self) {
        if self.node.is_woken() {
            let mut waker = self
                .channel
                .state
                .borrow_mut()
                .pass_on_wakeup(WaiterKind::Receiver);
            wake_each(|| waker.take());
        } else {
            remove_from_the_waiting_queue(self.node.as_ref(), &self.channel.state);
        }
    }
}

impl<T> LocalReceiver<T> {
    /// Receives data from this channel, suspending until an item arrives or
    /// the sender is dropped.
    ///
    /// Any woken sender is notified only after this receiver has cleared its
    /// own wakeup flag and unlinked from the wait queue, so a reentrant send
    /// cannot wake this completing receiver and lose its wakeup.
    pub async fn recv(&self) -> Option<T> {
        let result = Waiter::new(
            WaiterKind::Receiver,
            || self.channel.state.borrow_mut().recv_one(),
            &self.channel,
        )
        .await;
        result.map(|(item, mw)| {
            mw.wake();
            item
        })
    }

    /// Converts this receiver into a [`Stream`] yielding items until the sender
    /// is dropped.
    pub fn stream(&self) -> impl Stream<Item = T> + '_ {
        ChannelStream::new(&self.channel)
    }

    /// Receives an item if one is queued, without waiting.
    ///
    /// Releases the internal `RefCell` borrow before waking any blocked sender
    /// so a synchronous sender waker can reenter the channel without a borrow
    /// conflict.
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        let result = self.channel.state.borrow_mut().recv_one();
        match result {
            PollResult::Ready(Some((item, mw))) => {
                mw.wake();
                Ok(item)
            }
            PollResult::Ready(None) => Err(TryRecvError::Closed),
            PollResult::Pending => Err(TryRecvError::Empty),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waiter_that_is_not_waiting_goes_without_touching_the_state() {
        let (_sender, receiver) = new_unbounded::<u8>();
        let waiter = Waiter::new(
            WaiterKind::Receiver,
            || PollResult::Ready(()),
            &receiver.channel,
        );
        let borrowed = receiver.channel.state.borrow_mut();
        drop(waiter);
        drop(borrowed);
    }

    /// Regression test: deferring sender wake until after `Waiter` clears its
    /// old notification and unlinks prevents a reentrant send from waking the
    /// completing receiver and losing a wakeup meant for the next waiter.
    #[test]
    fn spurious_recv_poll_preserves_wakeup_when_sender_waker_reenters() {
        use alloc::sync::Arc;
        use core::{
            pin::pin,
            sync::atomic::{AtomicUsize, Ordering},
        };
        use std::task::Wake;

        std::thread_local! {
            static ON_WAKE: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        }

        struct ScopedWake;
        impl Wake for ScopedWake {
            fn wake(self: Arc<Self>) {
                let callback = ON_WAKE.with(|slot| slot.borrow_mut().take());
                if let Some(callback) = callback {
                    callback();
                }
            }
        }

        struct CountWake(AtomicUsize);
        impl Wake for CountWake {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let _clear = scopeguard::guard((), |()| {
            ON_WAKE.with(|slot| {
                slot.borrow_mut().take();
            });
        });

        let (sender, receiver) = new_bounded::<u8>(1);
        let sender = Rc::new(sender);
        let receiver = Rc::new(receiver);

        let r_a = receiver.clone();
        let mut fut_a = Box::pin(async move { r_a.recv().await });
        let mut cx_noop = Context::from_waker(Waker::noop());
        assert!(fut_a.as_mut().poll(&mut cx_noop).is_pending());

        let mut fut_b = pin!(receiver.recv());
        assert!(fut_b.as_mut().poll(&mut cx_noop).is_pending());

        let c_wakes = Arc::new(CountWake(AtomicUsize::new(0)));
        let c_waker = Waker::from(c_wakes.clone());
        let mut cx_c = Context::from_waker(&c_waker);
        let mut fut_c = pin!(receiver.recv());
        assert!(fut_c.as_mut().poll(&mut cx_c).is_pending());

        sender.try_send(1).unwrap();

        let s_y = sender.clone();
        let mut send_y = Box::pin(async move { s_y.send(2).await });
        let sy_waker = Waker::from(Arc::new(ScopedWake));
        let mut cx_sy = Context::from_waker(&sy_waker);
        assert!(send_y.as_mut().poll(&mut cx_sy).is_pending());

        ON_WAKE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                drop(fut_a);
                let mut cx = Context::from_waker(Waker::noop());
                assert!(matches!(send_y.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
            }));
        });

        assert_eq!(fut_b.as_mut().poll(&mut cx_noop), Poll::Ready(Some(1)));
        assert_eq!(
            c_wakes.0.load(Ordering::Relaxed),
            1,
            "receiver C must be woken for Y instead of losing the wakeup on B"
        );
        assert_eq!(fut_c.as_mut().poll(&mut cx_c), Poll::Ready(Some(2)));
    }

    /// Regression test: `try_recv` must release its `RefCell` borrow before
    /// waking a blocked sender so a synchronous sender waker can immediately
    /// poll `send()` without panicking with a borrow conflict.
    #[test]
    fn try_recv_releases_channel_borrow_before_waking_sender() {
        use alloc::sync::Arc;
        use std::task::Wake;

        std::thread_local! {
            static ON_WAKE: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        }

        struct ScopedWake;
        impl Wake for ScopedWake {
            fn wake(self: Arc<Self>) {
                let callback = ON_WAKE.with(|slot| slot.borrow_mut().take());
                if let Some(callback) = callback {
                    callback();
                }
            }
        }

        let _clear = scopeguard::guard((), |()| {
            ON_WAKE.with(|slot| {
                slot.borrow_mut().take();
            });
        });

        let (sender, receiver) = new_bounded::<u8>(1);
        let sender = Rc::new(sender);
        sender.try_send(10).unwrap();

        let s_y = sender.clone();
        let mut send_y = Box::pin(async move { s_y.send(20).await });
        let sy_waker = Waker::from(Arc::new(ScopedWake));
        let mut cx_sy = Context::from_waker(&sy_waker);
        assert!(send_y.as_mut().poll(&mut cx_sy).is_pending());

        ON_WAKE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut cx = Context::from_waker(Waker::noop());
                assert!(matches!(send_y.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
            }));
        });

        assert_eq!(receiver.try_recv(), Ok(10));
        assert_eq!(receiver.try_recv(), Ok(20));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
    }

    /// Regression test: if a stale waker's `Drop` refills the bounded channel
    /// between `Waiter` observing room and `LocalSender::send` calling
    /// `try_send`, `send` must loop and wait again instead of surfacing
    /// `SendError::WouldBlock`.
    #[test]
    fn send_retries_when_waker_drop_refills_channel_before_push() {
        use alloc::sync::Arc;
        use core::{
            pin::pin,
            sync::atomic::{AtomicUsize, Ordering},
        };
        use std::task::Wake;

        std::thread_local! {
            static ON_DROP: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        }

        struct DropWake;
        impl Wake for DropWake {
            fn wake(self: Arc<Self>) {}
        }
        impl Drop for DropWake {
            fn drop(&mut self) {
                let callback = ON_DROP.with(|slot| slot.borrow_mut().take());
                if let Some(callback) = callback {
                    callback();
                }
            }
        }

        struct CountWake(AtomicUsize);
        impl Wake for CountWake {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let _clear = scopeguard::guard((), |()| {
            ON_DROP.with(|slot| {
                slot.borrow_mut().take();
            });
        });

        let (sender, receiver) = new_bounded::<u8>(2);
        let sender = Rc::new(sender);
        sender.try_send(1).unwrap();
        sender.try_send(2).unwrap();

        let mut cx_noop = Context::from_waker(Waker::noop());
        let mut send_a = pin!(sender.send(10));
        assert!(send_a.as_mut().poll(&mut cx_noop).is_pending());

        let drop_waker = Waker::from(Arc::new(DropWake));
        let mut cx_drop = Context::from_waker(&drop_waker);
        let mut send_b = pin!(sender.send(3));
        assert!(send_b.as_mut().poll(&mut cx_drop).is_pending());
        drop(drop_waker);

        assert_eq!(receiver.try_recv(), Ok(1));

        let refiller = sender.clone();
        ON_DROP.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                refiller.try_send(99).unwrap();
            }));
        });

        let b_wakes = Arc::new(CountWake(AtomicUsize::new(0)));
        let b_waker = Waker::from(b_wakes.clone());
        let mut cx_b = Context::from_waker(&b_waker);
        assert!(send_b.as_mut().poll(&mut cx_b).is_pending());

        assert_eq!(receiver.try_recv(), Ok(2));
        assert_eq!(b_wakes.0.load(Ordering::Relaxed), 1);
        assert!(matches!(
            send_b.as_mut().poll(&mut cx_b),
            Poll::Ready(Ok(()))
        ));

        assert_eq!(receiver.try_recv(), Ok(99));
        assert_eq!(receiver.try_recv(), Ok(3));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
    }

    struct WakeCounter(core::sync::atomic::AtomicUsize);

    impl std::task::Wake for WakeCounter {
        fn wake(self: alloc::sync::Arc<Self>) {
            self.0.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
    }

    struct PanicWake {
        msg: &'static str,
        calls: core::sync::atomic::AtomicUsize,
    }

    impl std::task::Wake for PanicWake {
        fn wake(self: alloc::sync::Arc<Self>) {
            self.calls
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            panic!("{}", self.msg);
        }
    }

    fn count_waker() -> (alloc::sync::Arc<WakeCounter>, Waker) {
        let counter = alloc::sync::Arc::new(WakeCounter(core::sync::atomic::AtomicUsize::new(0)));
        (counter.clone(), Waker::from(counter))
    }

    fn panic_waker(msg: &'static str) -> (alloc::sync::Arc<PanicWake>, Waker) {
        let state = alloc::sync::Arc::new(PanicWake {
            msg,
            calls: core::sync::atomic::AtomicUsize::new(0),
        });
        (state.clone(), Waker::from(state))
    }

    fn panic_message<'a>(payload: &'a (dyn core::any::Any + Send + 'static)) -> &'a str {
        payload
            .downcast_ref::<&'static str>()
            .copied()
            .or_else(|| {
                payload
                    .downcast_ref::<alloc::string::String>()
                    .map(alloc::string::String::as_str)
            })
            .unwrap_or("")
    }

    /// Walkthrough test: cancelling a woken `recv`, `send`, or `stream` waiter
    /// hands off its wakeup to the next parked waiter in FIFO order.
    #[test]
    fn woken_drop_hands_off_wakeup_across_recv_send_and_stream() {
        use core::{pin::pin, sync::atomic::Ordering};

        let mut cx_noop = Context::from_waker(Waker::noop());

        let (tx, rx) = new_unbounded::<u8>();
        let mut r1 = Box::pin(rx.recv());
        let (r2_wakes, r2_waker) = count_waker();
        let mut cx_r2 = Context::from_waker(&r2_waker);
        let mut r2 = pin!(rx.recv());
        assert!(r1.as_mut().poll(&mut cx_noop).is_pending());
        assert!(r2.as_mut().poll(&mut cx_r2).is_pending());
        tx.try_send(1).unwrap();
        assert_eq!(r2_wakes.0.load(Ordering::Relaxed), 0);
        drop(r1);
        assert_eq!(r2_wakes.0.load(Ordering::Relaxed), 1);
        assert_eq!(r2.as_mut().poll(&mut cx_r2), Poll::Ready(Some(1)));

        let (tx, rx) = new_bounded::<u8>(1);
        tx.try_send(0).unwrap();
        let mut s1 = Box::pin(tx.send(10));
        let (s2_wakes, s2_waker) = count_waker();
        let mut cx_s2 = Context::from_waker(&s2_waker);
        let mut s2 = pin!(tx.send(20));
        assert!(s1.as_mut().poll(&mut cx_noop).is_pending());
        assert!(s2.as_mut().poll(&mut cx_s2).is_pending());
        assert_eq!(rx.try_recv(), Ok(0));
        assert_eq!(s2_wakes.0.load(Ordering::Relaxed), 0);
        drop(s1);
        assert_eq!(s2_wakes.0.load(Ordering::Relaxed), 1);
        assert!(matches!(s2.as_mut().poll(&mut cx_s2), Poll::Ready(Ok(()))));
        assert_eq!(rx.try_recv(), Ok(20));

        let (tx, rx) = new_unbounded::<u8>();
        let mut stream1 = rx.stream();
        let (stream2_wakes, stream2_waker) = count_waker();
        let mut cx_stream2 = Context::from_waker(&stream2_waker);
        let mut stream2 = rx.stream();
        assert!(Pin::new(&mut stream1).poll_next(&mut cx_noop).is_pending());
        assert!(Pin::new(&mut stream2)
            .poll_next(&mut cx_stream2)
            .is_pending());
        tx.try_send(7).unwrap();
        assert_eq!(stream2_wakes.0.load(Ordering::Relaxed), 0);
        drop(stream1);
        assert_eq!(stream2_wakes.0.load(Ordering::Relaxed), 1);
        assert_eq!(
            Pin::new(&mut stream2).poll_next(&mut cx_stream2),
            Poll::Ready(Some(7))
        );
    }

    /// Regression test: outside stack unwinding, dropping a woken `recv`,
    /// `send`, or `stream` waiter propagates a panicking handoff waker while
    /// leaving the channel unborrowed and the next waiter runnable.
    #[test]
    fn woken_waiter_and_stream_normal_drop_propagates_waker_panic() {
        use core::{pin::pin, sync::atomic::Ordering};
        use std::panic::{self, AssertUnwindSafe};

        let mut cx_noop = Context::from_waker(Waker::noop());

        let (tx, rx) = new_unbounded::<u8>();
        let mut r1 = Box::pin(rx.recv());
        let (r2_state, r2_waker) = panic_waker("recv normal drop wake panic");
        let mut cx_r2 = Context::from_waker(&r2_waker);
        let mut r2 = pin!(rx.recv());
        assert!(r1.as_mut().poll(&mut cx_noop).is_pending());
        assert!(r2.as_mut().poll(&mut cx_r2).is_pending());
        tx.try_send(11).unwrap();
        let err = panic::catch_unwind(AssertUnwindSafe(move || drop(r1)))
            .expect_err("normal recv drop must propagate waker panic");
        assert_eq!(panic_message(err.as_ref()), "recv normal drop wake panic");
        assert_eq!(r2_state.calls.load(Ordering::Relaxed), 1);
        assert_eq!(r2.as_mut().poll(&mut cx_noop), Poll::Ready(Some(11)));

        let (tx, rx) = new_bounded::<u8>(1);
        tx.try_send(0).unwrap();
        let mut s1 = Box::pin(tx.send(1));
        let (s2_state, s2_waker) = panic_waker("send normal drop wake panic");
        let mut cx_s2 = Context::from_waker(&s2_waker);
        let mut s2 = pin!(tx.send(2));
        assert!(s1.as_mut().poll(&mut cx_noop).is_pending());
        assert!(s2.as_mut().poll(&mut cx_s2).is_pending());
        assert_eq!(rx.try_recv(), Ok(0));
        let err = panic::catch_unwind(AssertUnwindSafe(move || drop(s1)))
            .expect_err("normal send drop must propagate waker panic");
        assert_eq!(panic_message(err.as_ref()), "send normal drop wake panic");
        assert_eq!(s2_state.calls.load(Ordering::Relaxed), 1);
        assert!(matches!(
            s2.as_mut().poll(&mut cx_noop),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(rx.try_recv(), Ok(2));

        let (tx, rx) = new_unbounded::<u8>();
        let mut stream1 = rx.stream();
        let (stream2_state, stream2_waker) = panic_waker("stream normal drop wake panic");
        let mut cx_stream2 = Context::from_waker(&stream2_waker);
        let mut stream2 = rx.stream();
        assert!(Pin::new(&mut stream1).poll_next(&mut cx_noop).is_pending());
        assert!(Pin::new(&mut stream2)
            .poll_next(&mut cx_stream2)
            .is_pending());
        tx.try_send(33).unwrap();
        let err = panic::catch_unwind(AssertUnwindSafe(move || drop(stream1)))
            .expect_err("normal stream drop must propagate waker panic");
        assert_eq!(panic_message(err.as_ref()), "stream normal drop wake panic");
        assert_eq!(stream2_state.calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            Pin::new(&mut stream2).poll_next(&mut cx_noop),
            Poll::Ready(Some(33))
        );
    }

    #[cfg(feature = "std")]
    mod std_unwind_tests {
        use super::*;
        use alloc::sync::Arc;
        use core::{
            pin::pin,
            sync::atomic::{AtomicUsize, Ordering},
        };
        use std::{
            panic::{self, AssertUnwindSafe},
            task::Wake,
        };

        struct PanickingPayload;

        impl Drop for PanickingPayload {
            fn drop(&mut self) {
                panic!("secondary payload drop panic");
            }
        }

        struct PanicsWithBomb(AtomicUsize);

        impl Wake for PanicsWithBomb {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
                panic::panic_any(PanickingPayload);
            }
        }

        fn bomb_waker() -> (Arc<PanicsWithBomb>, Waker) {
            let state = Arc::new(PanicsWithBomb(AtomicUsize::new(0)));
            (state.clone(), Waker::from(state))
        }

        fn assert_outer_unwind(expected: &'static str, body: impl FnOnce()) {
            let err = panic::catch_unwind(AssertUnwindSafe(body))
                .expect_err("outer unwind must propagate");
            assert_eq!(panic_message(err.as_ref()), expected);
        }

        fn park_fut<F: Future>(fut: Pin<&mut F>, waker: &Waker) {
            assert!(fut.poll(&mut Context::from_waker(waker)).is_pending());
        }

        fn park_stream<S: Stream>(stream: Pin<&mut S>, waker: &Waker) {
            assert!(stream
                .poll_next(&mut Context::from_waker(waker))
                .is_pending());
        }

        /// Guards against a panicking receiver waker aborting the process when
        /// a woken `recv()` `Waiter` drops during stack unwinding, and verifies
        /// chained unwind handoff to a surviving waiter including payload-drop
        /// bombs.
        #[test]
        fn woken_receiver_drop_during_unwind_suppresses_panicking_waker_and_hands_off() {
            let noop = Waker::noop();
            let mut cx = Context::from_waker(noop);

            let (tx, rx) = new_unbounded::<u8>();
            let (r2_state, r2_waker) = panic_waker("recv unwind wake panic");
            let (mut r1, mut r2) = (Box::pin(rx.recv()), pin!(rx.recv()));
            park_fut(r1.as_mut(), noop);
            park_fut(r2.as_mut(), &r2_waker);
            tx.try_send(1).unwrap();
            assert_outer_unwind("outer recv unwind", move || {
                let _held = r1;
                panic!("outer recv unwind");
            });
            assert_eq!(r2_state.calls.load(Ordering::Relaxed), 1);
            assert_eq!(r2.as_mut().poll(&mut cx), Poll::Ready(Some(1)));

            let (tx, rx) = new_unbounded::<u8>();
            let (bomb_state, bomb) = bomb_waker();
            let (r3_wakes, r3_waker) = count_waker();
            let (mut r1, mut r2, mut r3) =
                (Box::pin(rx.recv()), Box::pin(rx.recv()), pin!(rx.recv()));
            park_fut(r1.as_mut(), noop);
            park_fut(r2.as_mut(), &bomb);
            park_fut(r3.as_mut(), &r3_waker);
            tx.try_send(2).unwrap();
            assert_outer_unwind("outer recv bomb unwind", move || {
                let _second = r2;
                let _first = r1;
                panic!("outer recv bomb unwind");
            });
            assert_eq!(bomb_state.0.load(Ordering::Relaxed), 1);
            assert_eq!(r3_wakes.0.load(Ordering::Relaxed), 1);
            assert_eq!(r3.as_mut().poll(&mut cx), Poll::Ready(Some(2)));
        }

        /// Guards against a panicking sender waker aborting the process when a
        /// woken `send()` `Waiter` drops during stack unwinding, and verifies
        /// chained unwind handoff wakes a surviving sender.
        #[test]
        fn woken_sender_drop_during_unwind_suppresses_panicking_waker_and_hands_off() {
            let noop = Waker::noop();
            let mut cx = Context::from_waker(noop);

            let (tx, rx) = new_bounded::<u8>(1);
            tx.try_send(0).unwrap();
            let (s2_state, s2_waker) = panic_waker("send unwind wake panic");
            let (mut s1, mut s2) = (Box::pin(tx.send(10)), pin!(tx.send(20)));
            park_fut(s1.as_mut(), noop);
            park_fut(s2.as_mut(), &s2_waker);
            assert_eq!(rx.try_recv(), Ok(0));
            assert_outer_unwind("outer send unwind", move || {
                let _held = s1;
                panic!("outer send unwind");
            });
            assert_eq!(s2_state.calls.load(Ordering::Relaxed), 1);
            assert!(matches!(s2.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
            assert_eq!(rx.try_recv(), Ok(20));

            let (tx, rx) = new_bounded::<u8>(1);
            tx.try_send(0).unwrap();
            let (bomb_state, bomb) = bomb_waker();
            let (s3_wakes, s3_waker) = count_waker();
            let mut s1 = Box::pin(tx.send(10));
            let mut s2 = Box::pin(tx.send(20));
            let mut s3 = pin!(tx.send(30));
            park_fut(s1.as_mut(), noop);
            park_fut(s2.as_mut(), &bomb);
            park_fut(s3.as_mut(), &s3_waker);
            assert_eq!(rx.try_recv(), Ok(0));
            assert_outer_unwind("outer send bomb unwind", move || {
                let _second = s2;
                let _first = s1;
                panic!("outer send bomb unwind");
            });
            assert_eq!(bomb_state.0.load(Ordering::Relaxed), 1);
            assert_eq!(s3_wakes.0.load(Ordering::Relaxed), 1);
            assert!(matches!(s3.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
            assert_eq!(rx.try_recv(), Ok(30));
        }

        /// Guards against a panicking receiver waker aborting the process when
        /// a woken `ChannelStream` drops during stack unwinding, and verifies
        /// chained unwind handoff including payload-drop bombs.
        #[test]
        fn woken_stream_drop_during_unwind_suppresses_panicking_waker_and_hands_off() {
            let noop = Waker::noop();
            let mut cx = Context::from_waker(noop);

            let (tx, rx) = new_unbounded::<u8>();
            let (s2_state, s2_waker) = panic_waker("stream unwind wake panic");
            let (mut s1, mut s2) = (rx.stream(), rx.stream());
            park_stream(Pin::new(&mut s1), noop);
            park_stream(Pin::new(&mut s2), &s2_waker);
            tx.try_send(10).unwrap();
            assert_outer_unwind("outer stream unwind", move || {
                let _held = s1;
                panic!("outer stream unwind");
            });
            assert_eq!(s2_state.calls.load(Ordering::Relaxed), 1);
            assert_eq!(Pin::new(&mut s2).poll_next(&mut cx), Poll::Ready(Some(10)));

            let (tx, rx) = new_unbounded::<u8>();
            let (bomb_state, bomb) = bomb_waker();
            let (s3_wakes, s3_waker) = count_waker();
            let (mut s1, mut s2, mut s3) = (rx.stream(), rx.stream(), rx.stream());
            park_stream(Pin::new(&mut s1), noop);
            park_stream(Pin::new(&mut s2), &bomb);
            park_stream(Pin::new(&mut s3), &s3_waker);
            tx.try_send(20).unwrap();
            assert_outer_unwind("outer stream bomb unwind", move || {
                let _second = s2;
                let _first = s1;
                panic!("outer stream bomb unwind");
            });
            assert_eq!(bomb_state.0.load(Ordering::Relaxed), 1);
            assert_eq!(s3_wakes.0.load(Ordering::Relaxed), 1);
            assert_eq!(Pin::new(&mut s3).poll_next(&mut cx), Poll::Ready(Some(20)));
        }
    }
}
