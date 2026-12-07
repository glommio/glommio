//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use crate::{channels::TryRecvError, GlommioError};
use futures_lite::stream::Stream;

#[derive(Debug)]
/// Send endpoint to the `local_channel`
pub struct LocalSender<T> {
    inner: glommio_core::channels::local_channel::LocalSender<T>,
}

#[derive(Debug)]
/// Receive endpoint to the `local_channel`
///
/// The `LocalReceiver` provides an interface compatible with [`StreamExt`] and
/// will keep yielding elements until the sender is destroyed.
///
/// # Examples
///
/// ```
/// use futures_lite::StreamExt;
/// use glommio::{channels::local_channel, LocalExecutor};
///
/// let ex = LocalExecutor::default();
/// ex.run(async move {
///     let (sender, mut receiver) = local_channel::new_unbounded();
///
///     let h = glommio::spawn_local(async move {
///         let sum = receiver.stream().fold(0, |acc, x| acc + x).await;
///         assert_eq!(sum, 45);
///     })
///     .detach();
///
///     for i in 0..10 {
///         sender.try_send(i);
///     }
///     drop(sender);
///     h.await;
/// });
/// ```
///
/// [`StreamExt`]: https://docs.rs/futures/0.3.6/futures/stream/trait.StreamExt.html
pub struct LocalReceiver<T> {
    inner: glommio_core::channels::local_channel::LocalReceiver<T>,
}

/// Creates a new `local_channel` with unbounded capacity
///
/// # Examples
/// ```
/// use futures_lite::StreamExt;
/// use glommio::{channels::local_channel, LocalExecutor};
///
/// let ex = LocalExecutor::default();
/// ex.run(async move {
///     let (sender, receiver) = local_channel::new_unbounded();
///     let h = glommio::spawn_local(async move {
///         assert_eq!(receiver.stream().next().await.unwrap(), 0);
///     })
///     .detach();
///     sender.try_send(0);
///     drop(sender);
///     h.await;
/// });
/// ```
pub fn new_unbounded<T>() -> (LocalSender<T>, LocalReceiver<T>) {
    let (tx, rx) = glommio_core::channels::local_channel::new_unbounded();
    (LocalSender { inner: tx }, LocalReceiver { inner: rx })
}

/// Creates a new `local_channel` with capacity limited to the `size` argument
///
/// A `size` of zero is taken as one, as
/// [`shared_channel::new_bounded`](crate::channels::shared_channel::new_bounded)
/// does. Neither is a rendezvous channel, and a channel with no room would
/// make every send wait until the receiver is dropped.
///
/// # Examples
/// ```
/// use futures_lite::StreamExt;
/// use glommio::{channels::local_channel, LocalExecutor};
///
/// let ex = LocalExecutor::default();
/// ex.run(async move {
///     let (sender, receiver) = local_channel::new_bounded(1);
///     assert_eq!(sender.is_full(), false);
///     sender.try_send(0);
///     assert_eq!(sender.is_full(), true);
///     receiver.stream().next().await.unwrap();
///     assert_eq!(sender.is_full(), false);
/// });
/// ```
pub fn new_bounded<T>(size: usize) -> (LocalSender<T>, LocalReceiver<T>) {
    let (tx, rx) = glommio_core::channels::local_channel::new_bounded(size);
    (LocalSender { inner: tx }, LocalReceiver { inner: rx })
}

#[allow(clippy::len_without_is_empty)]
impl<T> LocalSender<T> {
    /// Sends data into this channel.
    ///
    /// It returns a [`GlommioError::Closed`] encapsulating a [`BrokenPipe`] if
    /// the receiver is destroyed. It returns a [`GlommioError::WouldBlock`]
    /// encapsulating a [`WouldBlock`] if this is a bounded channel that has no
    /// more capacity
    ///
    /// # Examples
    /// ```
    /// use futures_lite::StreamExt;
    /// use glommio::{channels::local_channel, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (sender, receiver) = local_channel::new_bounded(1);
    ///     sender.try_send(0);
    ///     sender.try_send(0).unwrap_err(); // no more capacity
    ///     receiver.stream().next().await.unwrap(); // now we have capacity again
    ///     drop(receiver); // but because the receiver is destroyed send will err
    ///     sender.try_send(0).unwrap_err();
    /// });
    /// ```
    ///
    /// [`BrokenPipe`]: https://doc.rust-lang.org/std/io/enum.ErrorKind.html#variant.BrokenPipe
    /// [`WouldBlock`]: https://doc.rust-lang.org/std/io/enum.ErrorKind.html#variant.WouldBlock
    /// [`Other`]: https://doc.rust-lang.org/std/io/enum.ErrorKind.html#variant.Other
    /// [`io::Error`]: https://doc.rust-lang.org/std/io/struct.Error.html
    pub fn try_send(&self, item: T) -> Result<(), GlommioError<T>> {
        self.inner.try_send(item).map_err(GlommioError::from_send)
    }

    /// Sends data into this channel when it is ready to receive it
    ///
    /// For an unbounded channel this is just a more expensive version of
    /// [`try_send`]. Prefer to use [`try_send`] instead.
    ///
    /// For a bounded channel this will push to the channel when the channel is
    /// ready to receive data.
    ///
    /// # Examples
    /// ```
    /// use glommio::{channels::local_channel, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (sender, receiver) = local_channel::new_bounded(1);
    ///     sender.send(0).await.unwrap();
    ///     drop(receiver);
    /// });
    /// ```
    ///
    /// [`try_send`]: struct.LocalSender.html#method.try_send
    pub async fn send(&self, item: T) -> Result<(), GlommioError<T>> {
        self.inner.send(item).await.map_err(GlommioError::from_send)
    }

    /// Checks if there is room to send data in this channel
    ///
    /// # Examples
    /// ```
    /// use glommio::{channels::local_channel, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (sender, receiver) = local_channel::new_bounded(1);
    ///     assert_eq!(sender.is_full(), false);
    ///     sender.try_send(0);
    ///     assert_eq!(sender.is_full(), true);
    ///     drop(receiver);
    /// });
    /// ```
    #[inline]
    pub fn is_full(&self) -> bool {
        self.inner.is_full()
    }

    /// Returns the number of items still queued in this channel
    ///
    /// # Examples
    /// ```
    /// use futures_lite::StreamExt;
    /// use glommio::{channels::local_channel, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (sender, mut receiver) = local_channel::new_unbounded();
    ///     sender.try_send(0);
    ///     sender.try_send(0);
    ///     assert_eq!(sender.len(), 2);
    ///     receiver.stream().next().await.unwrap();
    ///     assert_eq!(sender.len(), 1);
    ///     drop(receiver);
    /// });
    /// ```
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.len()
    }
}

impl<T> LocalReceiver<T> {
    /// Receives data from this channel
    ///
    /// If the sender is no longer available it returns [`None`]. Otherwise,
    /// block until an item is available and returns it wrapped in [`Some`]
    ///
    /// Notice that this is also available as a Stream. Whether to consume from
    /// a stream or `recv` is up to the application. The biggest difference
    /// is that [`StreamExt`]'s [`next`] method takes a mutable reference to
    /// self. If the LocalReceiver is, say, behind an [`Rc`] it may be more
    /// ergonomic to `recv`.
    ///
    /// # Examples
    /// ```
    /// use glommio::{channels::local_channel, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (sender, receiver) = local_channel::new_bounded(1);
    ///     sender.send(0).await.unwrap();
    ///     let x = receiver.recv().await.unwrap();
    ///     assert_eq!(x, 0);
    /// });
    /// ```
    ///
    /// [`None`]: https://doc.rust-lang.org/std/option/enum.Option.html#variant.None
    /// [`Some`]: https://doc.rust-lang.org/std/option/enum.Option.html#variant.Some
    /// [`StreamExt`]: https://docs.rs/futures-lite/2.6.0/futures_lite/stream/index.html
    /// [`next`]: https://docs.rs/futures-lite/2.6.0/futures_lite/stream/trait.StreamExt.html#method.next
    /// [`Rc`]: https://doc.rust-lang.org/std/rc/struct.Rc.html
    pub async fn recv(&self) -> Option<T> {
        self.inner.recv().await
    }

    /// Converts receiver into the ['Stream'] instance.
    /// Each ['Stream'] instance may handle only single receiver and can not be
    /// shared between ['Tasks'].
    pub fn stream(&self) -> impl Stream<Item = T> + '_ {
        self.inner.stream()
    }

    /// Receives an item if one is queued, without waiting.
    ///
    /// Returns [`TryRecvError::Empty`] when nothing is queued but the sender
    /// is still there, and [`TryRecvError::Closed`] only once the sender is
    /// gone and every item it sent has been received. Taking an item makes
    /// room in a bounded channel, and wakes a sender waiting for it, just as
    /// [`recv`] does.
    ///
    /// # Examples
    /// ```
    /// use glommio::{
    ///     channels::{local_channel, TryRecvError},
    ///     LocalExecutor,
    /// };
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (sender, receiver) = local_channel::new_bounded(1);
    ///     assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
    ///     sender.try_send(0).unwrap();
    ///     drop(sender);
    ///     assert_eq!(receiver.try_recv(), Ok(0));
    ///     assert_eq!(receiver.try_recv(), Err(TryRecvError::Closed));
    /// });
    /// ```
    ///
    /// [`recv`]: Self::recv
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.inner.try_recv()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{enclose, ResourceType};
    use futures_lite::stream::{self, StreamExt};
    use rusty_fork::rusty_fork_test;
    use std::{
        cell::{Cell, RefCell},
        future::Future,
        pin::Pin,
        rc::Rc,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        task::{Context, Poll, Wake, Waker},
        time::Duration,
    };

    #[test]
    fn producer_consumer() {
        test_executor!(async move {
            let (sender, receiver) = new_unbounded();

            let handle = crate::spawn_local(async move {
                let sum = receiver.stream().fold(0, |acc, x| acc + x).await;
                assert_eq!(sum, 10);
            })
            .detach();

            for _ in 0..10 {
                sender.try_send(1).unwrap();
            }
            drop(sender);
            handle.await;
        });
    }

    #[test]
    fn producer_parallel_consumer() {
        use futures::{future, stream::StreamExt};

        test_executor!(async move {
            let (sender, receiver) = new_unbounded();

            let handle = crate::spawn_local(async move {
                let mut sum = 0;
                receiver
                    .stream()
                    .for_each_concurrent(1000, |x| {
                        sum += x;
                        future::ready(())
                    })
                    .await;
                assert_eq!(sum, 10);
            })
            .detach();

            for _ in 0..10 {
                sender.try_send(1).unwrap();
            }
            drop(sender);

            handle.await;
        });
    }

    #[test]
    fn producer_receiver_serialized() {
        test_executor!(async move {
            let (sender, receiver) = new_unbounded();

            for _ in 0..10 {
                sender.try_send(1).unwrap();
            }
            drop(sender);

            let handle = crate::spawn_local(async move {
                let sum = receiver.stream().fold(0, |acc, x| acc + x).await;
                assert_eq!(sum, 10);
            })
            .detach();

            handle.await;
        });
    }

    #[test]
    fn producer_early_drop_receiver() {
        test_executor!(async move {
            let (sender, receiver) = new_unbounded();

            let handle = crate::spawn_local(async move {
                let sum = receiver.stream().take(3).fold(0, |acc, x| acc + x).await;
                assert_eq!(sum, 3);
            })
            .detach();

            loop {
                match sender.try_send(1) {
                    Ok(_) => crate::executor().yield_task_queue_now().await,
                    err => {
                        matches!(err, Err(GlommioError::WouldBlock(ResourceType::Channel(1))));
                        break;
                    }
                }
            }
            handle.await;
        });
    }

    #[test]
    fn producer_bounded_early_error() {
        test_executor!(async move {
            let (sender, receiver) = new_bounded(1);
            sender.try_send(0).unwrap();
            sender.try_send(0).unwrap_err();
            drop(receiver);
        });
    }

    #[test]
    fn producer_bounded_has_capacity() {
        test_executor!(async move {
            let (sender, receiver) = new_bounded(1);
            assert!(!sender.is_full());
            sender.try_send(0).unwrap();
            assert!(sender.is_full());
            drop(receiver);
        });
    }

    #[test]
    fn producer_bounded_ping_pong() {
        test_executor!(async move {
            let (sender, receiver) = new_bounded(1);

            let handle = crate::spawn_local(async move {
                let sum = receiver.stream().fold(0, |acc, x| acc + x).await;
                assert_eq!(sum, 10);
            })
            .detach();

            for _ in 0..10 {
                sender.send(1).await.unwrap();
            }
            drop(sender);
            handle.await;
        });
    }

    /// Guards against a channel made with no room, where every send waited
    /// for a receiver that was already waiting for it.
    #[test]
    fn a_channel_bounded_at_zero_still_delivers() {
        test_executor!(async move {
            let (sender, receiver) = new_bounded(0);
            let handle =
                crate::spawn_local(
                    async move { receiver.stream().fold(0, |acc, x| acc + x).await },
                )
                .detach();
            crate::timer::timeout(Duration::from_secs(5), async {
                for _ in 0..3 {
                    sender.send(1).await.unwrap();
                }
                Ok(())
            })
            .await
            .expect("a send on a channel bounded at zero never completed");
            drop(sender);
            assert_eq!(handle.await, Some(3));
        });
    }

    #[derive(Default)]
    struct WakeFlag(AtomicBool);

    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    fn flagged() -> (Arc<WakeFlag>, Waker) {
        let flag = Arc::new(WakeFlag::default());
        (flag.clone(), Waker::from(flag))
    }

    fn noop() -> Context<'static> {
        Context::from_waker(Waker::noop())
    }

    fn is_closed<T>(sent: Poll<Result<(), GlommioError<T>>>) -> bool {
        matches!(sent, Poll::Ready(Err(GlommioError::Closed(_))))
    }

    /// Guards against a send to a full channel waiting forever for a
    /// receiver that is already gone.
    #[test]
    fn sending_to_a_full_channel_fails_once_the_receiver_is_gone() {
        let (sender, receiver) = new_bounded(1);
        sender.try_send(0).unwrap();
        drop(receiver);
        let mut send = Box::pin(sender.send(1));
        assert!(is_closed(send.as_mut().poll(&mut noop())));
    }

    /// Guards against a send waiting on a full channel being woken by the
    /// receiver going away, only to wait again.
    #[test]
    fn a_waiting_send_fails_when_the_receiver_goes() {
        let (sender, receiver) = new_bounded(1);
        sender.try_send(0).unwrap();
        let (woken, waker) = flagged();
        let mut send = Box::pin(sender.send(1));
        assert!(send
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        drop(receiver);
        assert!(woken.0.load(Ordering::Relaxed));
        assert!(is_closed(
            send.as_mut().poll(&mut Context::from_waker(&waker))
        ));
    }

    type Receiving = Pin<Box<dyn Future<Output = Option<u8>>>>;

    thread_local! {
        static PARKED: RefCell<Option<Receiving>> = const { RefCell::new(None) };
    }

    /// A waker that, when the last of it goes, drops the future in `PARKED`.
    struct DropsParked;

    #[allow(clippy::manual_noop_waker)]
    impl Wake for DropsParked {
        fn wake(self: Arc<Self>) {}
    }

    impl Drop for DropsParked {
        fn drop(&mut self) {
            drop(PARKED.with(|parked| parked.borrow_mut().take()));
        }
    }

    /// Guards against a waker being dropped while the channel is borrowed:
    /// what its drop runs may need the channel, here to take another waiter
    /// out of the queue.
    #[test]
    fn a_displaced_waker_is_dropped_with_the_channel_free() {
        let (_sender, receiver) = new_unbounded::<u8>();
        let receiver: &'static LocalReceiver<u8> = Box::leak(Box::new(receiver));
        let mut first: Receiving = Box::pin(receiver.recv());
        let mut second: Receiving = Box::pin(receiver.recv());
        let waker = Waker::from(Arc::new(DropsParked));
        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        drop(waker);
        assert!(second
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        PARKED.with(|parked| *parked.borrow_mut() = Some(second));

        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        assert!(PARKED.with(|parked| parked.borrow().is_none()));
        drop(first);
    }

    /// Guards against a stream that took an item while still queued, as a
    /// spurious poll lets it, holding on to the waker it queued with.
    #[test]
    fn a_stream_that_takes_an_item_unwoken_can_wait_again() {
        let (sender, receiver) = new_unbounded::<u8>();
        let mut noop = Context::from_waker(Waker::noop());
        let mut first = Box::pin(receiver.recv());
        let mut stream = receiver.stream();
        assert!(first.as_mut().poll(&mut noop).is_pending());
        assert!(stream.poll_next(&mut noop).is_pending());

        sender.try_send(1).unwrap();
        assert_eq!(stream.poll_next(&mut noop), Poll::Ready(Some(1)));
        assert!(stream.poll_next(&mut noop).is_pending());
        drop(stream);
        drop(first);
    }

    #[test]
    fn dropping_a_woken_sender_wakes_the_next() {
        let (sender, receiver) = new_bounded(1);
        sender.try_send(0).unwrap();
        let mut first = Box::pin(sender.send(1));
        let mut second = Box::pin(sender.send(2));
        let (flag, waker) = flagged();
        let mut cx = Context::from_waker(&waker);
        assert!(first.as_mut().poll(&mut noop()).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());

        let mut recv = Box::pin(receiver.recv());
        assert_eq!(recv.as_mut().poll(&mut noop()), Poll::Ready(Some(0)));
        drop(first);

        assert!(
            flag.0.load(Ordering::Relaxed),
            "the second sender was never woken"
        );
        assert!(matches!(second.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }

    #[test]
    fn dropping_a_woken_receiver_wakes_the_next() {
        let (sender, receiver) = new_unbounded();
        let mut first = Box::pin(receiver.recv());
        let mut second = Box::pin(receiver.recv());
        let (flag, waker) = flagged();
        let mut cx = Context::from_waker(&waker);
        assert!(first.as_mut().poll(&mut noop()).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());

        sender.try_send(7).unwrap();
        drop(first);

        assert!(
            flag.0.load(Ordering::Relaxed),
            "the second receiver was never woken"
        );
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Ready(Some(7)));
    }

    #[test]
    fn dropping_a_woken_stream_wakes_the_next() {
        let (sender, receiver) = new_unbounded();
        let mut first = receiver.stream();
        let mut second = Box::pin(receiver.recv());
        let (flag, waker) = flagged();
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut first).poll_next(&mut noop()).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());

        sender.try_send(7).unwrap();
        drop(first);

        assert!(
            flag.0.load(Ordering::Relaxed),
            "the second receiver was never woken"
        );
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Ready(Some(7)));
    }

    #[test]
    fn producer_bounded_previously_blocked_still_errors_out() {
        test_executor!(async move {
            let (sender, receiver) = new_bounded(1);

            let s = crate::spawn_local(async move {
                sender.try_send(0).unwrap();
                sender.send(0).await.unwrap_err();
            })
            .detach();

            let r = crate::spawn_local(async move {
                receiver.stream().next().await.unwrap();
                drop(receiver);
            })
            .detach();
            r.await;
            s.await;
        });
    }

    #[test]
    fn non_stream_receiver() {
        test_executor!(async move {
            let (sender, receiver) = new_bounded(1);

            let s = crate::spawn_local(async move {
                sender.try_send(0).unwrap();
                sender.send(0).await.unwrap_err();
            })
            .detach();

            let r = crate::spawn_local(async move {
                receiver.recv().await.unwrap();
                drop(receiver);
            })
            .detach();
            r.await;
            s.await;
        });
    }

    #[test]
    fn multiple_task_receivers() {
        test_executor!(async move {
            let (sender, receiver) = new_bounded(1);
            let receiver = Rc::new(receiver);

            let mut ret = Vec::new();
            for _ in 0..10 {
                ret.push(crate::spawn_local(enclose! {(receiver) async move {
                    receiver.recv().await.unwrap();
                }}));
            }

            for _ in 0..10 {
                sender.send(0).await.unwrap();
            }

            let recvd = stream::iter(ret).then(|f| f).count().await;
            assert_eq!(recvd, 10);
        });
    }

    #[test]
    fn try_recv_is_empty_until_the_sender_goes_then_closed() {
        let (sender, receiver) = new_unbounded::<u32>();
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
        drop(sender);
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Closed));
    }

    #[test]
    fn try_recv_drains_what_a_departed_sender_left_before_closing() {
        let (sender, receiver) = new_unbounded();
        sender.try_send(1).unwrap();
        sender.try_send(2).unwrap();
        drop(sender);
        assert_eq!(receiver.try_recv(), Ok(1));
        assert_eq!(receiver.try_recv(), Ok(2));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Closed));
    }

    /// Guards against `try_recv` making room in a bounded channel without
    /// waking the sender waiting for it.
    #[test]
    fn try_recv_wakes_a_sender_waiting_for_room() {
        let (sender, receiver) = new_bounded(1);
        sender.try_send(0).unwrap();
        let (woken, waker) = flagged();
        let mut cx = Context::from_waker(&waker);
        let mut send = Box::pin(sender.send(1));
        assert!(send.as_mut().poll(&mut cx).is_pending());

        assert_eq!(receiver.try_recv(), Ok(0));

        assert!(
            woken.0.load(Ordering::Relaxed),
            "the waiting sender was never woken"
        );
        assert!(matches!(send.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        assert_eq!(receiver.try_recv(), Ok(1));
    }

    /// The receiver is a handle to the shared channel and nothing more:
    /// `recv` and `stream` bring their own waiter nodes, so the receiver
    /// carries none and need not be pinned.
    #[test]
    fn a_receiver_is_one_pointer_and_unpin() {
        fn unpin<T: Unpin>() {}
        unpin::<LocalReceiver<u64>>();
        assert_eq!(
            std::mem::size_of::<LocalReceiver<u64>>(),
            std::mem::size_of::<usize>()
        );
    }

    /// Guards against `try_send` holding its `RefMut` borrow across `wake()`,
    /// which made an inline waker polling the receiver panic with
    /// `BorrowMutError`.
    #[test]
    fn a_receiver_polled_inside_try_send_wake_receives_the_item() {
        let (sender, receiver) = new_bounded(1);
        let got = Rc::new(Cell::new(None));
        crate::test_utils::poll_on_wake(enclose! { (got) async move {
            got.set(Some(receiver.recv().await));
        }});
        assert_eq!(got.get(), None);

        sender.try_send(42).unwrap();

        assert_eq!(got.get(), Some(Some(42)));
    }

    rusty_fork_test! {
        /// A waker that polls its receiver on the spot when the sender goes
        /// finds the channel closed, and the waiter behind it is woken too.
        /// Forked, since a waker woken under the channel's borrow aborted
        /// the process.
        #[test]
        fn a_receiver_polled_inside_its_wake_sees_the_sender_go() {
            let (sender, receiver) = new_unbounded::<u32>();
            let receiver = Rc::new(receiver);
            let got = Rc::new(Cell::new(None));
            crate::test_utils::poll_on_wake(enclose! { (receiver, got) async move {
                got.set(Some(receiver.recv().await));
            }});
            let (woken, waker) = flagged();
            let mut cx = Context::from_waker(&waker);
            let mut behind = Box::pin(receiver.recv());
            assert!(behind.as_mut().poll(&mut cx).is_pending());
            assert_eq!(got.get(), None);

            drop(sender);

            assert_eq!(got.get(), Some(None), "the receiver never saw the sender go");
            assert!(woken.0.load(Ordering::Relaxed), "the second receiver was never woken");
            assert_eq!(behind.as_mut().poll(&mut cx), Poll::Ready(None));
        }

        /// A waker that polls its sender on the spot when the receiver goes
        /// finds the channel closed. Forked for the same reason.
        #[test]
        fn a_sender_polled_inside_its_wake_sees_the_receiver_go() {
            let (sender, receiver) = new_bounded(1);
            sender.try_send(0).unwrap();
            let refused = Rc::new(Cell::new(None));
            crate::test_utils::poll_on_wake(enclose! { (refused) async move {
                let res = sender.send(1).await;
                refused.set(Some(matches!(res, Err(GlommioError::Closed(_)))));
            }});
            assert_eq!(refused.get(), None);

            drop(receiver);

            assert_eq!(refused.get(), Some(true), "the sender never saw the receiver go");
        }

        /// A waker that panics when the sender goes leaves the waiter behind
        /// it woken and out of the list, and the panic reaches the caller.
        /// Forked, since a waiter left linked failed the channel's own check
        /// during the unwind and aborted the process.
        #[test]
        fn a_panicking_waker_does_not_strand_the_waiters_behind_it() {
            struct Panics;
            impl Wake for Panics {
                fn wake(self: Arc<Self>) {
                    panic!("this waker panics");
                }
            }
            let (sender, receiver) = new_unbounded::<u32>();
            let panics = Waker::from(Arc::new(Panics));
            let (woken, waker) = flagged();
            let mut first = Box::pin(receiver.recv());
            let mut behind = Box::pin(receiver.recv());
            assert!(first.as_mut().poll(&mut Context::from_waker(&panics)).is_pending());
            assert!(behind.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());

            let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(sender)));

            assert!(dropped.is_err(), "the waker's panic was swallowed");
            assert!(woken.0.load(Ordering::Relaxed), "the second receiver was never woken");
            let mut cx = Context::from_waker(&waker);
            assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(None));
            assert_eq!(behind.as_mut().poll(&mut cx), Poll::Ready(None));
        }

        /// Guards against a panicking receiver waker aborting the process when
        /// `LocalSender::drop` runs during stack unwinding.
        #[test]
        fn a_panicking_waker_during_unwinding_wakes_waiters_without_aborting() {
            struct Panics;
            impl Wake for Panics {
                fn wake(self: Arc<Self>) {
                    panic!("this waker panics");
                }
            }
            let (sender, receiver) = new_unbounded::<u32>();
            let panics = Waker::from(Arc::new(Panics));
            let (woken, waker) = flagged();
            let mut first = Box::pin(receiver.recv());
            let mut behind = Box::pin(receiver.recv());
            assert!(first.as_mut().poll(&mut Context::from_waker(&panics)).is_pending());
            assert!(behind.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());

            let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _held = sender;
                panic!("outer panic");
            }))
            .expect_err("the outer panic was swallowed");

            assert_eq!(err.downcast_ref::<&'static str>().copied(), Some("outer panic"));
            assert!(woken.0.load(Ordering::Relaxed), "the second receiver was never woken");
            let mut cx = Context::from_waker(&waker);
            assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(None));
            assert_eq!(behind.as_mut().poll(&mut cx), Poll::Ready(None));
        }
    }
}
