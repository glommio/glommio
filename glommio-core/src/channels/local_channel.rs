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
                    pinned_node.take_woken();
                    remove_from_the_waiting_queue(pinned_node, &this.channel.state);
                    drop(prepared);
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

    fn recv_one(&mut self) -> PollResult<Option<(T, Option<Waker>)>> {
        match self.channel.pop_front() {
            Some(item) => PollResult::Ready(Some((item, wake_first(&mut self.send_waiters)))),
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
    pub async fn send(&self, item: T) -> Result<(), SendError<T>> {
        Waiter::new(WaiterKind::Sender, || self.wait_for_room(), &self.channel).await;
        self.try_send(item)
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
                    this.node.take_woken();
                    remove_from_the_waiting_queue(this.node.as_ref(), &this.channel.state);
                    let _stale = this.node.take_waker();
                    drop(prepared);

                    return Poll::Ready(result.map(|(ret, mw)| {
                        if let Some(waker) = mw {
                            waker.wake();
                        }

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
    pub async fn recv(&self) -> Option<T> {
        Waiter::new(WaiterKind::Receiver, || self.recv_one(), &self.channel).await
    }

    /// Converts this receiver into a [`Stream`] yielding items until the sender
    /// is dropped.
    pub fn stream(&self) -> impl Stream<Item = T> + '_ {
        ChannelStream::new(&self.channel)
    }

    /// Receives an item if one is queued, without waiting.
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        match self.recv_one() {
            PollResult::Ready(Some(item)) => Ok(item),
            PollResult::Ready(None) => Err(TryRecvError::Closed),
            PollResult::Pending => Err(TryRecvError::Empty),
        }
    }

    fn recv_one(&self) -> PollResult<Option<T>> {
        let result = self.channel.state.borrow_mut().recv_one();
        match result {
            PollResult::Pending => PollResult::Pending,
            PollResult::Ready(opt) => PollResult::Ready(opt.map(|(ret, mw)| {
                if let Some(w) = mw {
                    w.wake();
                }

                ret
            })),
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
}
