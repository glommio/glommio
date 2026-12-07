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
            let waker = this.channel.state.borrow_mut().pass_on_wakeup(kind);
            if let Some(waker) = waker {
                waker.wake();
            }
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
            let waker = self
                .channel
                .state
                .borrow_mut()
                .pass_on_wakeup(WaiterKind::Receiver);
            if let Some(waker) = waker {
                waker.wake();
            }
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
}
