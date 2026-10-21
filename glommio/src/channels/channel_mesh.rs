//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use std::{
    fmt::{self, Debug, Formatter},
    future::poll_fn,
    io::{Error, ErrorKind},
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};

use crate::{
    channels::shared_channel::{self, *},
    GlommioError, Result,
};

/// The error for an index that names no channel: the peer's own slot in a
/// full mesh, a slot the deprecated `Receivers::streams` emptied, or an index
/// past the last peer.
fn no_channel<T>(idx: usize, peers: usize, own_slot: &str) -> GlommioError<T> {
    let msg = if idx < peers {
        own_slot.into()
    } else {
        format!("Shard {idx} is invalid in the channel mesh")
    };
    GlommioError::IoError(Error::new(ErrorKind::InvalidInput, msg))
}

/// Sender side
#[derive(Debug)]
pub struct Senders<T: Send> {
    peer_id: usize,
    producer_id: Option<usize>,
    senders: Vec<Option<ConnectedSender<T>>>,
}

impl<T: Send> Senders<T> {
    /// Index of the local executor in the list of all peers
    pub fn peer_id(&self) -> usize {
        self.peer_id
    }

    /// Index of the local executor in the list of producers. It is `None`
    /// only for the empty senders a consumer gets from the deprecated
    /// `join` of a [`PartialMesh`].
    pub fn producer_id(&self) -> Option<usize> {
        self.producer_id
    }

    /// Number of peers to which messages can be sent.
    pub fn nr_consumers(&self) -> usize {
        self.senders.len()
    }

    /// Send a message to the idx-th consumer
    ///
    /// It returns a [`GlommioError::IoError`] encapsulating a [`InvalidInput`]
    /// if the idx is out of the range of available senders, or the sender
    /// is a placeholder in the case of full mesh.
    ///
    /// See [`ConnectedSender.send`] for how the underlying sender works.
    ///
    /// [`GlommioError::IoError`]: crate::GlommioError::IoError
    /// [`InvalidInput`]: https://doc.rust-lang.org/std/io/enum.ErrorKind.html#variant.InvalidInput
    /// [`ConnectedSender.send`]:
    /// crate::channels::shared_channel::ConnectedSender::send
    pub async fn send_to(&self, idx: usize, msg: T) -> Result<(), T> {
        match self.senders.get(idx) {
            Some(Some(consumer)) => consumer.send(msg).await,
            _ => Err(no_channel(
                idx,
                self.nr_consumers(),
                "Local message should not be sent via channel mesh",
            )),
        }
    }

    /// Send a message to the idx-th consumer
    ///
    /// It returns a [`GlommioError::IoError`] encapsulating a [`InvalidInput`]
    /// if the idx is out of the range of available senders, or the sender
    /// is a placeholder in the case of full mesh.
    ///
    /// See [`ConnectedSender.try_send`] for how the underlying sender works.
    ///
    /// [`GlommioError::IoError`]: crate::GlommioError::IoError
    /// [`InvalidInput`]: https://doc.rust-lang.org/std/io/enum.ErrorKind.html#variant.InvalidInput
    /// [`ConnectedSender.try_send`]:
    /// crate::channels::shared_channel::ConnectedSender::try_send
    pub fn try_send_to(&self, idx: usize, msg: T) -> Result<(), T> {
        match self.senders.get(idx) {
            Some(Some(consumer)) => consumer.try_send(msg),
            _ => Err(no_channel(
                idx,
                self.nr_consumers(),
                "Local message should not be sent via channel mesh",
            )),
        }
    }

    /// Close the senders
    pub fn close(&self) {
        for sender in self.senders.iter().flatten() {
            sender.close();
        }
    }
}

/// Receiver side
#[derive(Debug)]
pub struct Receivers<T: Send> {
    peer_id: usize,
    consumer_id: Option<usize>,
    receivers: Vec<Option<ConnectedReceiver<T>>>,
}

impl<T: Send> Receivers<T> {
    /// Index of the local executor in the list of all peers
    pub fn peer_id(&self) -> usize {
        self.peer_id
    }

    /// Index of the local executor in the list of consumers. It is `None`
    /// only for the empty receivers a producer gets from the deprecated
    /// `join` of a [`PartialMesh`].
    pub fn consumer_id(&self) -> Option<usize> {
        self.consumer_id
    }

    /// Number of peers from which message can be received.
    pub fn nr_producers(&self) -> usize {
        self.receivers.len()
    }

    /// Receive a message from the idx-th producer
    ///
    /// It returns a [`GlommioError::IoError`] encapsulating a [`InvalidInput`]
    /// if the idx is out of the range of available receivers, or the
    /// receiver is a placeholder in the case of full mesh.
    ///
    /// See [`ConnectedReceiver.recv`] for how the underlying sender works.
    ///
    /// [`GlommioError::IoError`]: crate::GlommioError::IoError
    /// [`InvalidInput`]: https://doc.rust-lang.org/std/io/enum.ErrorKind.html#variant.InvalidInput
    /// [`ConnectedReceiver.recv`]:
    /// crate::channels::shared_channel::ConnectedReceiver::recv
    pub async fn recv_from(&self, idx: usize) -> Result<Option<T>, ()> {
        match self.receivers.get(idx) {
            Some(Some(producer)) => Ok(producer.recv().await),
            _ => Err(no_channel(
                idx,
                self.nr_producers(),
                "Local message should not be received from channel mesh",
            )),
        }
    }

    /// Consumes the receivers, giving each [`ConnectedReceiver`] with the id
    /// of its upstream producer.
    ///
    /// [`ConnectedReceiver`]: ../shared_channel/struct.ConnectedReceiver.html
    pub fn into_streams(self) -> Vec<(usize, ConnectedReceiver<T>)> {
        self.receivers
            .into_iter()
            .enumerate()
            .filter_map(|(idx, recv)| recv.map(|recv| (idx, recv)))
            .collect()
    }

    /// Returns a vec of [`ConnectedReceiver`]s with the id of their upstream
    /// producers.
    ///
    /// The receivers are taken out, so nothing can be received through
    /// `self` afterwards. [`into_streams`](Self::into_streams) says so in
    /// its signature.
    ///
    /// [`ConnectedReceiver`]: ../shared_channel/struct.ConnectedReceiver.html
    #[deprecated(note = "use `into_streams`, which consumes the receivers it empties")]
    pub fn streams(&mut self) -> Vec<(usize, ConnectedReceiver<T>)> {
        self.receivers
            .iter_mut()
            .enumerate()
            .flat_map(|(idx, recv)| recv.take().map(|recv| (idx, recv)))
            .collect()
    }
}

#[allow(deprecated)]
struct Peer {
    executor_id: usize,
    role: Role,
    /// The waker of this peer's join while it waits for the mesh to fill.
    /// One per peer, so a withdrawn peer takes its waker with it and a join
    /// polled by a new waker replaces the old one.
    waker: Option<Waker>,
}

#[allow(deprecated)]
impl Peer {
    fn new(role: Role) -> Self {
        Self {
            executor_id: crate::executor().id(),
            role,
            waker: None,
        }
    }
}

/// The role an executor plays in the mesh
#[deprecated(
    note = "a role is given by the call that joins: `join_producer` or `join_consumer` on a partial mesh, `join` on a full one"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The executor produces message
    Producer,
    /// The executor consumes message
    Consumer,
    /// The executor produces and consumes message
    Both,
}

#[allow(deprecated)]
impl Role {
    fn is_producer(&self) -> bool {
        Self::Consumer.ne(self)
    }

    fn is_consumer(&self) -> bool {
        Self::Producer.ne(self)
    }
}

struct JoinState<T: Send> {
    peers: Vec<Peer>,
    ready: bool,
    senders: Vec<Vec<Option<SharedSender<T>>>>,
    receivers: Vec<Vec<Option<SharedReceiver<T>>>>,
}

impl<T: Send> JoinState<T> {
    fn new(nr_peers: usize) -> Self {
        let mut senders: Vec<Vec<Option<SharedSender<T>>>> = Vec::with_capacity(nr_peers);
        let mut receivers: Vec<Vec<Option<SharedReceiver<T>>>> = Vec::with_capacity(nr_peers);

        for _ in 0..nr_peers {
            senders.push((0..nr_peers).map(|_| None).collect());
            receivers.push((0..nr_peers).map(|_| None).collect());
        }

        Self {
            peers: Vec::new(),
            ready: false,
            senders,
            receivers,
        }
    }
}

/// An adapter for MeshBuilder
///
/// It tells a full mesh from a partial one and is implemented by [`Full`]
/// and [`Partial`]. It is not meant to be implemented elsewhere: a mesh can
/// only be built through [`MeshBuilder::full`] and [`MeshBuilder::partial`].
#[allow(deprecated)]
pub trait MeshAdapter: Clone {
    /// Determine whether a channel should be created between a pair of peers
    /// considering their roles.
    fn connect(&self, from: &Role, to: &Role) -> bool;

    /// Determine whether we are building a full mesh, when placeholders should
    /// be inserted into the list senders/receivers
    fn is_full(&self) -> bool;
}

/// Adapter for full mesh
#[derive(Clone, Debug)]
pub struct Full;

#[allow(deprecated)]
impl MeshAdapter for Full {
    fn connect(&self, _: &Role, _: &Role) -> bool {
        true
    }

    fn is_full(&self) -> bool {
        true
    }
}

/// Alias for full mesh builder
pub type FullMesh<T> = MeshBuilder<T, Full>;

/// Adapter for partial mesh
#[derive(Clone, Debug)]
pub struct Partial;

#[allow(deprecated)]
impl MeshAdapter for Partial {
    fn connect(&self, from: &Role, to: &Role) -> bool {
        matches!((from, to), (Role::Producer, Role::Consumer))
    }

    fn is_full(&self) -> bool {
        false
    }
}

/// Alias for partial mesh builder
pub type PartialMesh<T> = MeshBuilder<T, Partial>;

/// A builder for channel mesh
pub struct MeshBuilder<T: Send, A: MeshAdapter> {
    nr_peers: usize,
    channel_size: usize,
    state: Arc<Mutex<JoinState<T>>>,
    adapter: A,
}

impl<T: Send, A: MeshAdapter> Clone for MeshBuilder<T, A> {
    fn clone(&self) -> Self {
        Self {
            nr_peers: self.nr_peers,
            channel_size: self.channel_size,
            state: self.state.clone(),
            adapter: self.adapter.clone(),
        }
    }
}

impl<T: Send, A: MeshAdapter> Debug for MeshBuilder<T, A> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_fmt(format_args!(
            "MeshBuilder {{ nr_peers: {} }}",
            self.nr_peers
        ))
    }
}

#[allow(deprecated)]
impl<T: 'static + Send> MeshBuilder<T, Full> {
    /// Create a full mesh builder.
    pub fn full(nr_peers: usize, channel_size: usize) -> Self {
        Self::new(nr_peers, channel_size, Full)
    }

    /// Join a full mesh
    pub async fn join(self) -> Result<(Senders<T>, Receivers<T>), ()> {
        self.join_with(Role::Both).await
    }
}

#[allow(deprecated)]
impl<T: 'static + Send> MeshBuilder<T, Partial> {
    /// Create a partial mesh builder.
    pub fn partial(nr_peers: usize, channel_size: usize) -> Self {
        Self::new(nr_peers, channel_size, Partial)
    }

    /// Join a partial mesh
    ///
    /// A producer gets no receivers and a consumer no senders, so one half
    /// of what this returns is always empty.
    ///
    /// # Errors
    ///
    /// A partial mesh connects producers to consumers and has no place for
    /// a peer that is both. Joining as [`Role::Both`] is an [`InvalidInput`]
    /// error and takes no seat in the mesh; a [`FullMesh`] connects every
    /// peer to every other. The seat stays free, so the peers that did join
    /// keep waiting until some peer joins in its place.
    ///
    /// The errors of [`join_producer`](Self::join_producer) apply as well.
    ///
    /// [`InvalidInput`]: https://doc.rust-lang.org/std/io/enum.ErrorKind.html#variant.InvalidInput
    #[deprecated(
        note = "use `join_producer` or `join_consumer`, which return only the half that has channels"
    )]
    pub async fn join(self, role: Role) -> Result<(Senders<T>, Receivers<T>), ()> {
        if role == Role::Both {
            return Err(GlommioError::IoError(Error::new(
                ErrorKind::InvalidInput,
                "A partial mesh has no peers that both produce and consume; use a full mesh",
            )));
        }
        self.join_with(role).await
    }

    /// Join a partial mesh as a producer, with a sender to every consumer.
    ///
    /// # Errors
    ///
    /// Joining a mesh that already has all its peers is an error, and so is
    /// joining one mesh twice from the same executor.
    pub async fn join_producer(self) -> Result<Senders<T>, ()> {
        let (senders, _) = self.join_with(Role::Producer).await?;
        Ok(senders)
    }

    /// Join a partial mesh as a consumer, with a receiver from every
    /// producer.
    ///
    /// # Errors
    ///
    /// Joining a mesh that already has all its peers is an error, and so is
    /// joining one mesh twice from the same executor.
    pub async fn join_consumer(self) -> Result<Receivers<T>, ()> {
        let (_, receivers) = self.join_with(Role::Consumer).await?;
        Ok(receivers)
    }
}

#[allow(deprecated)]
impl<T: 'static + Send, A: MeshAdapter> MeshBuilder<T, A> {
    fn new(nr_peers: usize, channel_size: usize, adapter: A) -> Self {
        MeshBuilder {
            nr_peers,
            channel_size,
            state: Arc::new(Mutex::new(JoinState::new(nr_peers))),
            adapter,
        }
    }

    /// Returns number of all peers in the mesh
    pub fn nr_peers(&self) -> usize {
        self.nr_peers
    }

    #[allow(no_comments_allowed)]
    async fn register(&self, role: Role) -> Result<(usize, usize), ()> {
        let (is_last, exec_id) = {
            let mut state = self.state.lock().unwrap();

            if state.peers.len() == self.nr_peers {
                return Err(GlommioError::IoError(Error::other(
                    "The channel mesh is full.",
                )));
            }

            let exec_id = crate::executor().id();
            let Err(index) = state
                .peers
                .binary_search_by(|n| n.executor_id.cmp(&exec_id))
            else {
                return Err(GlommioError::IoError(Error::other(
                    "Should not join a mesh more than once.",
                )));
            };

            state.peers.insert(index, Peer::new(role));

            let is_last = state.peers.len() == self.nr_peers;
            if is_last {
                let n = state.peers.len();
                for from_idx in 0..n {
                    for to_idx in 0..n {
                        if from_idx == to_idx {
                            continue;
                        }

                        let from_role = state.peers[from_idx].role;
                        let to_role = state.peers[to_idx].role;

                        if self.adapter.connect(&from_role, &to_role) {
                            let (tx, rx) = shared_channel::new_bounded(self.channel_size);
                            state.senders[from_idx][to_idx] = Some(tx);
                            state.receivers[from_idx][to_idx] = Some(rx);
                        }
                    }
                }

                state.ready = true;
                let waiters: Vec<Waker> = state
                    .peers
                    .iter_mut()
                    .filter_map(|peer| peer.waker.take())
                    .collect();
                drop(state);
                for waiter in waiters {
                    waiter.wake();
                }
            }

            (is_last, exec_id)
        };

        if !is_last {
            let registration = scopeguard::guard((), |()| self.withdraw(exec_id));
            poll_fn(|cx| {
                let mut state = self.state.lock().unwrap();
                if state.ready {
                    return Poll::Ready(());
                }
                let index = state
                    .peers
                    .binary_search_by(|p| p.executor_id.cmp(&exec_id))
                    .expect("a waiting peer keeps its seat");
                let peer = &mut state.peers[index];
                if peer
                    .waker
                    .as_ref()
                    .is_some_and(|waker| waker.will_wake(cx.waker()))
                {
                    return Poll::Pending;
                }
                let replaced = peer.waker.replace(cx.waker().clone());
                drop(state);
                drop(replaced);
                Poll::Pending
            })
            .await;
            scopeguard::ScopeGuard::into_inner(registration);
        }

        let state = self.state.lock().unwrap();
        // At this point `ready` is true and `peers` is stable: the peers list
        // is frozen once `ready` flips.

        let peer_id = state
            .peers
            .binary_search_by(|p| p.executor_id.cmp(&exec_id))
            .unwrap();

        let role_id = state.peers[..peer_id]
            .iter()
            .filter(|p| p.role == role)
            .count();

        Ok((peer_id, role_id))
    }

    /// Takes back the registration of a join dropped while waiting for the
    /// mesh to fill: the seat is freed if the mesh is not complete yet, and
    /// otherwise the peer's channels are dropped so the others see them
    /// closed. A poisoned mesh is left as it is.
    ///
    /// Relies on the last joiner building the channels under the same lock
    /// that seats it, so a mesh is never full without being ready.
    fn withdraw(&self, exec_id: usize) {
        let (senders, receivers): (Vec<_>, Vec<_>) = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            let Ok(index) = state
                .peers
                .binary_search_by(|p| p.executor_id.cmp(&exec_id))
            else {
                return;
            };
            if !state.ready {
                let withdrawn = state.peers.remove(index);
                drop(state);
                drop(withdrawn);
                return;
            }
            (0..self.nr_peers)
                .map(|i| {
                    (
                        state.senders[index][i].take(),
                        state.receivers[i][index].take(),
                    )
                })
                .unzip()
        };
        drop((senders, receivers));
    }

    async fn join_with(self, role: Role) -> Result<(Senders<T>, Receivers<T>), ()> {
        let (peer_id, role_id) = self.register(role).await?;

        let (mut senders, mut receivers) = {
            let mut st = self.state.lock().unwrap();

            let mut row = Vec::with_capacity(self.nr_peers);
            let mut col = Vec::with_capacity(self.nr_peers);

            for i in 0..self.nr_peers {
                row.push(st.senders[peer_id][i].take());
                col.push(st.receivers[i][peer_id].take());
            }

            (row, col)
        };

        let producer_id = if role.is_producer() {
            Some(role_id)
        } else {
            None
        };

        let consumer_id = if role.is_consumer() {
            Some(role_id)
        } else {
            None
        };

        let mut senders_vec = Vec::with_capacity(self.nr_peers);
        let mut receivers_vec = Vec::with_capacity(self.nr_peers);

        for i in 0..self.nr_peers {
            let sender = senders[i].take();
            let receiver = receivers[i].take();

            let sender = sender.map(|s| crate::spawn_local(s.connect()).detach());
            let receiver = receiver.map(|r| crate::spawn_local(r.connect()).detach());

            match sender {
                None => {
                    if self.adapter.is_full() {
                        senders_vec.push(None)
                    }
                }
                Some(h) => senders_vec.push(Some(h.await.unwrap())),
            }

            match receiver {
                None => {
                    if self.adapter.is_full() {
                        receivers_vec.push(None)
                    }
                }
                Some(h) => receivers_vec.push(Some(h.await.unwrap())),
            }
        }

        Ok((
            Senders {
                peer_id,
                producer_id,
                senders: senders_vec,
            },
            Receivers {
                peer_id,
                consumer_id,
                receivers: receivers_vec,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use crate::{enclose, prelude::*};

    use super::*;

    fn join_within(
        mesh: MeshBuilder<u32, Full>,
    ) -> impl std::future::Future<Output = Result<(), ()>> {
        crate::timer::timeout(std::time::Duration::from_secs(2), async move {
            mesh.join().await.map(drop)
        })
    }

    /// Guards against a cancelled join keeping its seat, so the peer can
    /// never join again.
    #[test]
    fn a_peer_can_rejoin_after_cancelling_its_join() {
        let mesh = MeshBuilder::<u32, _>::full(2, 4);
        let (cancelled_tx, cancelled_rx) = std::sync::mpsc::channel();
        let a = LocalExecutorBuilder::default()
            .spawn(enclose! { (mesh) move || async move {
                {
                    let join = mesh.clone().join();
                    futures_lite::pin!(join);
                    assert!(futures_lite::future::poll_once(&mut join).await.is_none());
                }
                cancelled_tx.send(()).unwrap();
                join_within(mesh).await.expect("the rejoin failed");
            }})
            .unwrap();
        let b = LocalExecutorBuilder::default()
            .spawn(move || async move {
                cancelled_rx.recv().unwrap();
                join_within(mesh)
                    .await
                    .expect("the other peer never joined");
            })
            .unwrap();
        a.join().unwrap();
        b.join().unwrap();
    }

    /// Guards against a join cancelled after the mesh filled leaving the
    /// other peers waiting forever on channels nobody will connect.
    #[test]
    fn a_join_cancelled_after_the_mesh_filled_does_not_strand_the_others() {
        let mesh = MeshBuilder::<u32, _>::full(2, 4);
        let (registered_tx, registered_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let a = LocalExecutorBuilder::default()
            .spawn(enclose! { (mesh) move || async move {
                {
                    let join = mesh.clone().join();
                    futures_lite::pin!(join);
                    assert!(futures_lite::future::poll_once(&mut join).await.is_none());
                    registered_tx.send(()).unwrap();
                    while !mesh.state.lock().unwrap().ready {
                        crate::timer::sleep(std::time::Duration::from_millis(1)).await;
                    }
                }
                done_rx.recv().unwrap();
            }})
            .unwrap();
        let b = LocalExecutorBuilder::default()
            .spawn(move || async move {
                registered_rx.recv().unwrap();
                let joined = join_within(mesh).await;
                done_tx.send(()).unwrap();
                joined.expect("stranded by the cancelled join");
            })
            .unwrap();
        b.join().unwrap();
        a.join().unwrap();
    }

    /// A waker that does nothing, so a test can tell from its `Arc` whether
    /// the mesh still holds it.
    struct Tracked;

    impl futures::task::ArcWake for Tracked {
        fn wake_by_ref(_: &Arc<Self>) {}
    }

    /// Guards against a cancelled join leaving its waker in the mesh, where
    /// it keeps the cancelled task alive until the mesh fills.
    #[test]
    fn a_cancelled_join_releases_its_waker() {
        use std::{future::Future, pin::pin, task::Context};
        test_executor!(async move {
            let mesh = MeshBuilder::<u32, _>::full(2, 1);
            let tracked = Arc::new(Tracked);
            {
                let waker = futures::task::waker(tracked.clone());
                let join = pin!(mesh.clone().join());
                assert!(join.poll(&mut Context::from_waker(&waker)).is_pending());
            }
            assert_eq!(
                Arc::strong_count(&tracked),
                1,
                "the mesh still holds a cancelled join's waker"
            );
        });
    }

    /// Guards against a join polled by a new waker keeping the old one.
    #[test]
    fn a_join_polled_by_a_new_waker_releases_the_old_one() {
        use std::{future::Future, pin::pin, task::Context};
        test_executor!(async move {
            let mesh = MeshBuilder::<u32, _>::full(2, 1);
            let (first, second) = (Arc::new(Tracked), Arc::new(Tracked));
            let mut join = pin!(mesh.clone().join());
            {
                let waker = futures::task::waker(first.clone());
                assert!(join
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending());
            }
            {
                let waker = futures::task::waker(second.clone());
                assert!(join
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending());
            }
            assert_eq!(
                Arc::strong_count(&first),
                1,
                "the mesh kept the waker the join was polled by before"
            );
            assert_eq!(Arc::strong_count(&second), 2);
        });
    }

    /// A peer waiting for the others to join is not polled again until the
    /// last one arrives.
    #[test]
    fn waiting_for_peers_to_join_parks() {
        use std::{
            future::Future,
            pin::pin,
            sync::atomic::{AtomicBool, Ordering},
        };

        let mesh = MeshBuilder::<u32, _>::full(2, 1);
        let late_started = Arc::new(AtomicBool::new(false));
        let (parked_tx, parked_rx) = std::sync::mpsc::channel();
        let early = LocalExecutorBuilder::default()
            .spawn(enclose!((mesh, late_started) move || async move {
                let mut join = pin!(mesh.join());
                let mut parked = Some(parked_tx);
                let mut polls_while_alone = 0;
                poll_fn(|cx| {
                    if !late_started.load(Ordering::Acquire) {
                        polls_while_alone += 1;
                    }
                    let poll = join.as_mut().poll(cx);
                    if poll.is_pending() {
                        if let Some(parked) = parked.take() {
                            parked.send(()).unwrap();
                        }
                    }
                    poll.map(|joined| joined.unwrap())
                })
                .await;
                polls_while_alone
            }))
            .unwrap();
        parked_rx.recv().unwrap();
        let late = LocalExecutorBuilder::default()
            .spawn(move || async move {
                late_started.store(true, Ordering::Release);
                let _ = mesh.join().await.unwrap();
            })
            .unwrap();
        let polls_while_alone = early.join().unwrap();
        late.join().unwrap();
        assert_eq!(
            polls_while_alone, 1,
            "polled again before the last peer joined"
        );
    }

    #[test]
    fn test_channel_mesh() {
        do_test_channel_mesh(0, 0, 0);
        do_test_channel_mesh(1, 1, 1);
        do_test_channel_mesh(10, 10, 10);
    }

    #[test]
    fn test_peer_id_invariance() {
        let nr_peers = 10;
        let channel_size = 100;
        let builder1 = MeshBuilder::<i32, _>::full(nr_peers, channel_size);
        let builder2 = MeshBuilder::<usize, _>::full(nr_peers, channel_size);

        let executors = (0..nr_peers).map(|_| {
            LocalExecutorBuilder::default().spawn(
                enclose!((builder1, builder2) move || async move {
                    let (sender1, receiver1) = builder1.join().await.unwrap();
                    assert_eq!(sender1.peer_id(), receiver1.peer_id());

                    let (sender2, receiver2) = builder2.join().await.unwrap();
                    assert_eq!(sender2.peer_id(), receiver2.peer_id());

                    assert_eq!(sender1.peer_id(), sender2.peer_id());
                    assert_eq!(receiver1.peer_id(), receiver2.peer_id());
                }),
            )
        });

        for ex in executors.collect::<Vec<_>>() {
            ex.unwrap().join().unwrap();
        }
    }

    /// A second join from one executor fails on its own, without poisoning
    /// the mesh for the peers that join it properly.
    #[test]
    fn joining_twice_is_an_error_and_the_mesh_still_fills() {
        let mesh = MeshBuilder::<u32, _>::full(2, 1);
        let (refused_tx, refused_rx) = std::sync::mpsc::channel();
        let a = LocalExecutorBuilder::default()
            .spawn(enclose! { (mesh) move || async move {
                let first = mesh.clone().join();
                futures_lite::pin!(first);
                assert!(futures_lite::future::poll_once(&mut first).await.is_none());
                let refused = scopeguard::guard(refused_tx, |tx| {
                    let _ = tx.send(());
                });
                assert!(
                    mesh.join().await.is_err(),
                    "a second join from one executor was accepted"
                );
                drop(refused);
                crate::timer::timeout(std::time::Duration::from_secs(2), async move {
                    first.await.map(drop)
                })
                .await
                .expect("the first join did not complete");
            }})
            .unwrap();
        let b = LocalExecutorBuilder::default()
            .spawn(move || async move {
                refused_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                join_within(mesh)
                    .await
                    .expect("the other peer could not join");
            })
            .unwrap();
        a.join().unwrap();
        b.join().unwrap();
    }

    #[test]
    #[should_panic]
    #[allow(unused_must_use)]
    fn test_join_more_than_capacity() {
        do_test_channel_mesh(1, 1, 2);
    }

    fn do_test_channel_mesh(nr_peers: usize, channel_size: usize, nr_executors: usize) {
        let mesh_builder = MeshBuilder::full(nr_peers, channel_size);

        let executors = (0..nr_executors).map(|_| {
            LocalExecutorBuilder::default().spawn(enclose!((mesh_builder) move || async move {
                let (sender, receiver) = mesh_builder.join().await.unwrap();
                assert_eq!(nr_peers, sender.nr_consumers());
                assert_eq!(sender.peer_id, sender.producer_id.unwrap());
                assert_eq!(nr_peers, receiver.nr_producers());
                assert_eq!(receiver.peer_id, receiver.consumer_id.unwrap());

                crate::spawn_local(async move {
                    for peer in 0..sender.nr_consumers() {
                        if peer != sender.peer_id() {
                            sender.send_to(peer, (sender.peer_id(), peer)).await.unwrap();
                        }
                    }
                }).detach();

                for peer in 0..receiver.nr_producers() {
                    if peer != receiver.peer_id() {
                        assert_eq!((peer, receiver.peer_id()), receiver.recv_from(peer).await.unwrap().unwrap());
                    }
                }
            }))
        });

        for ex in executors.collect::<Vec<_>>() {
            ex.unwrap().join().unwrap();
        }
    }

    #[test]
    fn a_partial_mesh_joined_by_role_connects_producers_to_consumers() {
        let nr_producers = 2;
        let nr_consumers = 3;
        let mesh_builder = MeshBuilder::partial(5, 100);

        let producers = (0..nr_producers).map(|i| {
            LocalExecutorBuilder::default().spawn(enclose!((mesh_builder) move || async move {
                let sender = mesh_builder.join_producer().await.unwrap();
                assert_eq!(nr_consumers, sender.nr_consumers());
                assert_eq!(Some(i), sender.producer_id());

                for consumer_id in 0..sender.nr_consumers() {
                    sender.send_to(consumer_id, (i, consumer_id)).await.unwrap();
                }
            }))
        });

        let consumers = (0..nr_consumers).map(|i| {
            LocalExecutorBuilder::default().spawn(enclose!((mesh_builder) move || async move {
                let receiver = mesh_builder.join_consumer().await.unwrap();
                assert_eq!(nr_producers, receiver.nr_producers());
                assert_eq!(Some(i), receiver.consumer_id());

                for producer_id in 0..receiver.nr_producers() {
                    assert_eq!(
                        Some((producer_id, i)),
                        receiver.recv_from(producer_id).await.unwrap()
                    );
                }
            }))
        });

        for ex in producers.chain(consumers).collect::<Vec<_>>() {
            ex.unwrap().join().unwrap();
        }
    }

    fn invalid_input<T, U>(result: Result<T, U>) -> String {
        match result {
            Err(GlommioError::IoError(err)) if err.kind() == ErrorKind::InvalidInput => {
                err.to_string()
            }
            Err(_) => panic!("not an InvalidInput error"),
            Ok(_) => panic!("not an error"),
        }
    }

    /// Guards against a peer joining a partial mesh as both roles: it used
    /// to take a seat and come back with no channels at all.
    #[test]
    #[allow(deprecated)]
    fn joining_a_partial_mesh_as_both_is_an_error_and_takes_no_seat() {
        let mesh = MeshBuilder::<u32, _>::partial(2, 1);
        let producer = LocalExecutorBuilder::default()
            .spawn(enclose! { (mesh) move || async move {
                let refused = invalid_input(mesh.clone().join(Role::Both).await);
                assert!(refused.contains("full mesh"), "{refused}");
                let sender = mesh.join_producer().await.unwrap();
                sender.send_to(0, 7).await.unwrap();
            }})
            .unwrap();
        let consumer = LocalExecutorBuilder::default()
            .spawn(move || async move {
                let receiver = mesh.join_consumer().await.unwrap();
                assert_eq!(receiver.recv_from(0).await.unwrap(), Some(7));
            })
            .unwrap();
        producer.join().unwrap();
        consumer.join().unwrap();
    }

    #[test]
    fn the_streams_of_a_partial_mesh_come_with_their_producer_ids() {
        let mesh = MeshBuilder::<usize, _>::partial(3, 1);
        let producers = (0..2).map(|_| {
            LocalExecutorBuilder::default().spawn(enclose! { (mesh) move || async move {
                let sender = mesh.join_producer().await.unwrap();
                sender.send_to(0, sender.producer_id().unwrap()).await.unwrap();
            }})
        });
        let consumer =
            LocalExecutorBuilder::default().spawn(enclose! { (mesh) move || async move {
                let streams = mesh.join_consumer().await.unwrap().into_streams();
                assert_eq!(streams.len(), 2);
                for (producer, stream) in streams {
                    assert_eq!(stream.recv().await, Some(producer));
                }
            }});
        for ex in producers.chain(Some(consumer)).collect::<Vec<_>>() {
            ex.unwrap().join().unwrap();
        }
    }

    /// A full mesh keeps a slot for the peer itself, which has no channel,
    /// so its streams skip that id.
    #[test]
    fn the_streams_of_a_full_mesh_skip_the_peer_itself() {
        let mesh = MeshBuilder::<usize, _>::full(3, 1);
        let executors = (0..3).map(|_| {
            LocalExecutorBuilder::default().spawn(enclose! { (mesh) move || async move {
                let (sender, receiver) = mesh.join().await.unwrap();
                let me = sender.peer_id();
                for peer in (0..3).filter(|peer| *peer != me) {
                    sender.send_to(peer, me).await.unwrap();
                }
                let refused = invalid_input(sender.try_send_to(me, me));
                assert!(refused.contains("Local message"), "{refused}");
                let refused = invalid_input(receiver.recv_from(me).await);
                assert!(refused.contains("Local message"), "{refused}");
                let streams = receiver.into_streams();
                let ids: Vec<usize> = streams.iter().map(|(id, _)| *id).collect();
                let others: Vec<usize> = (0..3).filter(|peer| *peer != me).collect();
                assert_eq!(ids, others);
                for (producer, stream) in streams {
                    assert_eq!(stream.recv().await, Some(producer));
                }
            }})
        });
        for ex in executors.collect::<Vec<_>>() {
            ex.unwrap().join().unwrap();
        }
    }

    /// Guards against an index past the last peer being reported as the
    /// peer's own slot, which a partial mesh does not even have.
    #[test]
    fn an_index_past_the_last_peer_is_reported_as_invalid() {
        let mesh = MeshBuilder::<u32, _>::partial(2, 1);
        let producer = LocalExecutorBuilder::default()
            .spawn(enclose! { (mesh) move || async move {
                let sender = mesh.join_producer().await.unwrap();
                let refused = invalid_input(sender.try_send_to(1, 0));
                assert!(refused.contains("Shard 1 is invalid"), "{refused}");
                let refused = invalid_input(sender.send_to(1, 0).await);
                assert!(refused.contains("Shard 1 is invalid"), "{refused}");
            }})
            .unwrap();
        let consumer = LocalExecutorBuilder::default()
            .spawn(move || async move {
                let receiver = mesh.join_consumer().await.unwrap();
                let refused = invalid_input(receiver.recv_from(1).await);
                assert!(refused.contains("Shard 1 is invalid"), "{refused}");
            })
            .unwrap();
        producer.join().unwrap();
        consumer.join().unwrap();
    }

    #[test]
    #[allow(deprecated)]
    fn test_partial_mesh() {
        let nr_producers = 2;
        let nr_consumers = 3;
        let mesh_builder = MeshBuilder::partial(5, 100);

        let producers = (0..nr_producers).map(|i| {
            LocalExecutorBuilder::default().spawn(enclose!((mesh_builder) move || async move {
                let (sender, receiver) = mesh_builder.join(Role::Producer).await.unwrap();
                assert_eq!(nr_consumers, sender.nr_consumers());
                assert_eq!(Some(i), sender.producer_id());
                assert_eq!(0, receiver.nr_producers());
                assert_eq!(None, receiver.consumer_id());

                for consumer_id in 0..sender.nr_consumers() {
                    sender.send_to(consumer_id, (sender.producer_id().unwrap(), consumer_id)).await.unwrap();
                }
            }))
        });

        let consumers = (0..nr_consumers).map(|i| {
            LocalExecutorBuilder::default().spawn(enclose!((mesh_builder) move || async move {
                let (sender, receiver) = mesh_builder.join(Role::Consumer).await.unwrap();
                assert_eq!(0, sender.nr_consumers());
                assert_eq!(None, sender.producer_id());
                assert_eq!(nr_producers, receiver.nr_producers());
                assert_eq!(Some(i), receiver.consumer_id());

                for producer_id in 0..receiver.nr_producers() {
                    assert_eq!((producer_id, receiver.consumer_id().unwrap()), receiver.recv_from(producer_id).await.unwrap().unwrap());
                }
            }))
        });

        for ex in producers.chain(consumers).collect::<Vec<_>>() {
            ex.unwrap().join().unwrap();
        }
    }
}
