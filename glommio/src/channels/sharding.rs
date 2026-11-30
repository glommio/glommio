use std::{
    fmt::{self, Debug, Formatter},
    pin::Pin,
    rc::Rc,
};

use futures_lite::{Future, Stream, StreamExt};

use crate::{
    channels::channel_mesh::{FullMesh, Senders},
    sync::Gate,
    task::JoinHandle,
    GlommioError, ResourceType, Result,
};

/// Alias for return type of `Handler`
pub type HandlerResult = Pin<Box<dyn Future<Output = ()>>>;

/// Trait for handling sharded messages
pub trait Handler<T>: Clone {
    /// Handle a message either received from an external stream or forwarded
    /// from another peer.
    /// * `msg` - The message to handle.
    /// * `src_shard` - ID of the shard where the msg is from.
    /// * `cur_shard` - ID of the local shard.
    fn handle(&self, msg: T, src_shard: usize, cur_shard: usize) -> HandlerResult;
}

/// The public interface for sharding
pub struct Sharded<T: Send, H> {
    shard: Rc<Shard<T, H>>,
    /// Holds a pass per stream still being consumed, so `close` can wait for
    /// them without keeping anything for the streams that have finished.
    consumers: Gate,
    forward_tasks: Vec<JoinHandle<()>>,
}

impl<T: Send, H> Debug for Sharded<T, H> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "Sharded")
    }
}

/// Alias for sharding function
pub type ShardFn<T> = fn(&T, usize) -> usize;

impl<T: Send + 'static, H: Handler<T> + 'static> Sharded<T, H> {
    /// Join a full mesh for sharding
    pub async fn new(mesh: FullMesh<T>, shard_fn: ShardFn<T>, handler: H) -> Result<Self, ()> {
        let nr_shards = mesh.nr_peers();

        let (senders, receivers) = mesh.join().await?;

        let shard = Rc::new(Shard {
            nr_shards,
            shard_id: senders.peer_id(),
            shard_fn,
            senders,
            handler: handler.clone(),
        });

        let mut forward_tasks = Vec::with_capacity(nr_shards);
        for (src_shard, stream) in receivers.into_streams() {
            let handler = handler.clone();
            let cur_shard = shard.shard_id;
            let consumer = crate::spawn_local(async move {
                while let Some(msg) = stream.recv().await {
                    handler.handle(msg, src_shard, cur_shard).await;
                }
            });
            forward_tasks.push(consumer.detach());
        }

        Ok(Self {
            shard,
            consumers: Gate::new(),
            forward_tasks,
        })
    }

    /// Returns the total number of shards
    pub fn nr_shards(&self) -> usize {
        self.shard.nr_shards
    }

    /// Returns the shard_id associated with ourselves
    pub fn shard_id(&self) -> usize {
        self.shard.shard_id
    }

    /// Consume messages from a stream. It will return a
    /// [`GlommioError::Closed`] if this [`Sharded`] is closed. Otherwise,
    /// the function will return immediately after spawning a background
    /// task draining messages from the stream.
    ///
    /// [`GlommioError::Closed`]: crate::GlommioError::Closed
    pub fn handle<S: Stream<Item = T> + Unpin + 'static>(&mut self, messages: S) -> Result<(), S> {
        let Ok(pass) = self.consumers.enter() else {
            return Err(GlommioError::Closed(ResourceType::Channel(messages)));
        };
        let shard = self.shard.clone();
        crate::spawn_local(async move {
            shard.handle(messages).await;
            drop(pass);
        })
        .detach();
        Ok(())
    }

    /// Sends an individual message to a given shard.
    ///
    /// This function returns [`GlommioError::Closed`] if this [`Sharded`] is
    /// closed, or [`InvalidInput`] if the destination id is invalid.
    ///
    /// This function ignores the sharding function.
    ///
    /// [`GlommioError::Closed`]: crate::GlommioError::Closed
    /// [`InvalidInput`]: std::io::ErrorKind::InvalidInput
    pub async fn send_to(&self, dst_shard: usize, message: T) -> Result<(), T> {
        if !self.consumers.is_open() {
            return Err(GlommioError::Closed(ResourceType::Channel(message)));
        }
        self.shard.send_to(dst_shard, message).await
    }

    /// Sends an individual message to the correct shard.
    ///
    /// The correct shard is calculated using the sharding function in this
    /// `Sharded` object.
    ///
    /// This function returns [`GlommioError::Closed`] if this [`Sharded`] is
    /// closed.
    ///
    /// [`GlommioError::Closed`]: crate::GlommioError::Closed
    pub async fn send(&self, message: T) -> Result<(), T> {
        let dst_shard = (self.shard.shard_fn)(&message, self.shard.nr_shards);
        self.send_to(dst_shard, message).await
    }

    /// How many consumer streams `close` would still wait for.
    #[cfg(test)]
    fn tracked_consumers(&self) -> usize {
        self.consumers.passes()
    }

    /// Close this [`Sharded`] and wait for all existing background tasks to
    /// finish. No more consuming task will be spawned, but incoming
    /// messages from the streams consumed by existing background tasks
    /// will not be rejected. So it would be important to truncate the streams
    /// from upstream before calling this method to prevent it from hanging.
    pub async fn close(&mut self) {
        let _ = self.consumers.close().await;

        self.shard.close();

        while let Some(task) = self.forward_tasks.pop() {
            task.await;
        }
    }
}

struct Shard<T: Send, H> {
    nr_shards: usize,
    shard_id: usize,
    shard_fn: ShardFn<T>,
    senders: Senders<T>,
    handler: H,
}

impl<T: Send + 'static, H: Handler<T> + 'static> Shard<T, H> {
    async fn handle<S: Stream<Item = T> + Unpin>(&self, mut messages: S) {
        while let Some(msg) = messages.next().await {
            if self.send(msg).await.is_err() {
                break;
            }
        }
    }

    async fn send_to(&self, dst_shard: usize, msg: T) -> Result<(), T> {
        if dst_shard == self.shard_id {
            self.handler.handle(msg, self.shard_id, self.shard_id).await;
        } else {
            self.senders.send_to(dst_shard, msg).await?;
        }
        Ok(())
    }

    async fn send(&self, msg: T) -> Result<(), T> {
        let dst_shard = (self.shard_fn)(&msg, self.nr_shards);
        self.send_to(dst_shard, msg).await
    }

    fn close(&self) {
        self.senders.close();
    }
}

#[cfg(test)]
mod tests {
    use futures_lite::{future::ready, stream::repeat_with, FutureExt, StreamExt};

    use crate::{
        channels::{
            channel_mesh::MeshBuilder,
            sharding::{Handler, HandlerResult, Sharded},
        },
        enclose,
        prelude::*,
    };

    #[test]
    fn test_send() {
        type Msg = usize;

        let nr_shards = 10;

        fn shard_fn(msg: &Msg, nr_shards: usize) -> usize {
            *msg % nr_shards
        }

        #[derive(Clone)]
        struct RequestHandler {
            _nr_shards: usize,
        }

        impl Handler<Msg> for RequestHandler {
            fn handle(&self, msg: Msg, _src_shard: usize, cur_shard: usize) -> HandlerResult {
                assert_eq!(msg, cur_shard);
                ready(()).boxed_local()
            }
        }

        let mesh = MeshBuilder::full(nr_shards, 1024);

        let shards = (0..nr_shards).map(|_| {
            LocalExecutorBuilder::default().spawn(enclose!((mesh) move || async move {
                let handler = RequestHandler { _nr_shards: nr_shards };
                let mut sharded = Sharded::new(mesh, shard_fn, handler).await.unwrap();
                for i in 0..nr_shards {
                    sharded.send(i).await.unwrap();
                }
                sharded.close().await;
            }))
        });

        for s in shards.collect::<Vec<_>>() {
            s.unwrap().join().unwrap();
        }
    }

    #[test]
    fn test_send_to() {
        type Msg = usize;

        let nr_shards = 10;

        fn shard_fn(_msg: &Msg, _nr_shards: usize) -> usize {
            panic!("Should not be called")
        }

        #[derive(Clone)]
        struct RequestHandler {
            _nr_shards: usize,
        }

        impl Handler<Msg> for RequestHandler {
            fn handle(&self, msg: Msg, _src_shard: usize, cur_shard: usize) -> HandlerResult {
                assert_eq!(msg, cur_shard);
                ready(()).boxed_local()
            }
        }

        let mesh = MeshBuilder::full(nr_shards, 1024);

        let shards = (0..nr_shards).map(|_| {
            LocalExecutorBuilder::default().spawn(enclose!((mesh) move || async move {
                let handler = RequestHandler { _nr_shards: nr_shards };
                let mut sharded = Sharded::new(mesh, shard_fn, handler).await.unwrap();
                for i in 0..nr_shards {
                    sharded.send_to(i, i).await.unwrap();
                }
                sharded.send_to(nr_shards + 1 , nr_shards + 1).await.unwrap_err();
                sharded.close().await;
            }))
        });

        for s in shards.collect::<Vec<_>>() {
            s.unwrap().join().unwrap();
        }
    }

    #[test]
    fn test() {
        type Msg = i32;

        let nr_shards = 10;

        fn shard_fn(msg: &Msg, nr_shards: usize) -> usize {
            *msg as usize % nr_shards
        }

        #[derive(Clone)]
        struct RequestHandler {
            nr_shards: usize,
        }

        impl Handler<i32> for RequestHandler {
            fn handle(&self, msg: Msg, _src_shard: usize, cur_shard: usize) -> HandlerResult {
                assert_eq!(shard_fn(&msg, self.nr_shards), cur_shard);
                ready(()).boxed_local()
            }
        }

        let mesh = MeshBuilder::full(nr_shards, 1024);

        let shards = (0..nr_shards).map(|_| {
            LocalExecutorBuilder::default().spawn(enclose!((mesh) move || async move {
                let handler = RequestHandler { nr_shards };
                let mut sharded = Sharded::new(mesh, shard_fn, handler).await.unwrap();
                let messages = repeat_with(|| fastrand::i32(0..100)).take(1000);
                sharded.handle(messages).unwrap();
                sharded.close().await;
            }))
        });

        for s in shards.collect::<Vec<_>>() {
            s.unwrap().join().unwrap();
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{channels::channel_mesh::MeshBuilder, timer::sleep, LocalExecutorBuilder};
    use std::{sync::mpsc, time::Duration};

    #[derive(Clone)]
    struct Discard;

    impl Handler<u32> for Discard {
        fn handle(&self, _msg: u32, _src: usize, _cur: usize) -> HandlerResult {
            Box::pin(async {})
        }
    }

    fn to_other(msg: &u32, _nr_shards: usize) -> usize {
        *msg as usize
    }

    #[test]
    fn handle_after_close_is_refused() {
        test_executor!(async move {
            let mesh = MeshBuilder::full(1, 4);
            let mut sharded = Sharded::new(mesh, to_other, Discard).await.unwrap();
            sharded.close().await;
            let refused = sharded.handle(futures_lite::stream::iter(vec![0u32]));
            assert!(matches!(refused, Err(GlommioError::Closed(_))));
        });
    }

    #[test]
    fn sending_to_a_shard_that_is_gone_does_not_panic() {
        let mesh = MeshBuilder::full(2, 4);
        let (gone_tx, gone_rx) = mpsc::channel::<()>();
        let leaving = LocalExecutorBuilder::default()
            .spawn({
                let mesh = mesh.clone();
                move || async move {
                    let sharded = Sharded::new(mesh, to_other, Discard).await.unwrap();
                    sharded.shard_id()
                }
            })
            .unwrap();
        let staying = LocalExecutorBuilder::default()
            .spawn(move || async move {
                let mut sharded = Sharded::new(mesh, to_other, Discard).await.unwrap();
                gone_rx.recv().unwrap();
                let other = 1 - sharded.shard_id() as u32;
                sharded
                    .handle(futures_lite::stream::iter(vec![other, other]))
                    .unwrap();
                sleep(Duration::from_millis(50)).await;
                sharded.close().await;
            })
            .unwrap();
        leaving.join().unwrap();
        gone_tx.send(()).unwrap();
        staying.join().unwrap();
    }

    /// Counts the messages it is handed.
    #[derive(Clone, Default)]
    struct Count(Rc<std::cell::Cell<usize>>);

    impl Handler<u32> for Count {
        fn handle(&self, _msg: u32, _src: usize, _cur: usize) -> HandlerResult {
            self.0.set(self.0.get() + 1);
            Box::pin(async {})
        }
    }

    #[test]
    fn a_closed_sharded_refuses_its_own_shard_like_any_other() {
        let mesh = MeshBuilder::full(2, 4);
        let shards: Vec<_> = (0..2)
            .map(|_| {
                let mesh = mesh.clone();
                LocalExecutorBuilder::default()
                    .spawn(move || async move {
                        let count = Count::default();
                        let mut sharded =
                            Sharded::new(mesh, to_other, count.clone()).await.unwrap();
                        sharded.close().await;
                        for dst in 0..2u32 {
                            let refused = sharded.send_to(dst as usize, dst).await;
                            assert!(
                                matches!(
                                    refused,
                                    Err(GlommioError::Closed(ResourceType::Channel(m))) if m == dst
                                ),
                                "send_to({dst}) after close: {refused:?}"
                            );
                            let refused = sharded.send(dst).await;
                            assert!(
                                matches!(
                                    refused,
                                    Err(GlommioError::Closed(ResourceType::Channel(m))) if m == dst
                                ),
                                "send({dst}) after close: {refused:?}"
                            );
                        }
                        assert_eq!(count.0.get(), 0);
                    })
                    .unwrap()
            })
            .collect();
        for shard in shards {
            shard.join().unwrap();
        }
    }

    #[test]
    fn finished_streams_leave_nothing_behind() {
        test_executor!(async move {
            let count = Count::default();
            let mesh = MeshBuilder::full(1, 4);
            let mut sharded = Sharded::new(mesh, to_other, count.clone()).await.unwrap();
            for _ in 0..100 {
                sharded
                    .handle(futures_lite::stream::iter(vec![0u32]))
                    .unwrap();
            }
            while count.0.get() < 100 {
                futures_lite::future::yield_now().await;
            }
            assert_eq!(sharded.tracked_consumers(), 0);
            sharded.close().await;
        });
    }

    #[test]
    fn close_waits_for_a_stream_still_being_handled() {
        test_executor!(async move {
            let count = Count::default();
            let mesh = MeshBuilder::full(1, 4);
            let mut sharded = Sharded::new(mesh, to_other, count.clone()).await.unwrap();
            let (tx, rx) = futures::channel::mpsc::unbounded();
            sharded.handle(rx).unwrap();
            crate::spawn_local(async move {
                sleep(Duration::from_millis(10)).await;
                tx.unbounded_send(0u32).unwrap();
            })
            .detach();
            sharded.close().await;
            assert_eq!(count.0.get(), 1);
        });
    }
}
