//! A partial mesh can be joined by role from outside the crate, and the
//! receivers it gives can be turned into streams. None of it needs an item
//! that is deprecated.

#![deny(deprecated)]

use glommio::{
    channels::channel_mesh::{MeshBuilder, PartialMesh, Receivers, Senders},
    LocalExecutorBuilder,
};

#[test]
fn a_partial_mesh_is_joined_by_role_and_streamed() {
    let mesh: PartialMesh<u32> = MeshBuilder::partial(2, 1);

    let producer = LocalExecutorBuilder::default()
        .spawn({
            let mesh = mesh.clone();
            move || async move {
                let senders: Senders<u32> = mesh.join_producer().await.unwrap();
                senders.send_to(0, 7).await.unwrap();
            }
        })
        .unwrap();
    let consumer = LocalExecutorBuilder::default()
        .spawn(move || async move {
            let receivers: Receivers<u32> = mesh.join_consumer().await.unwrap();
            let mut streams = receivers.into_streams();
            let (producer_id, stream) = streams.pop().unwrap();
            assert!(streams.is_empty());
            assert_eq!(producer_id, 0);
            assert_eq!(stream.recv().await, Some(7));
        })
        .unwrap();

    producer.join().unwrap();
    consumer.join().unwrap();
}
