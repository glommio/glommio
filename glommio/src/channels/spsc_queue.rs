//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.

#[doc(inline)]
pub use glommio_core::channels::spsc_queue::{make, Consumer, Producer};

/// Internal shared-channel bridge implemented privately for `glommio-core`'s
/// [`Producer`] and [`Consumer`] without exposing inherent methods or public
/// trait impls.
pub(crate) trait BufferHalf {
    type Item;

    fn connect(&self, id: usize);
    fn peer_id(&self) -> usize;

    /// Marks the *other* half disconnected.
    fn disconnect_peer(&self);

    /// Returns the total capacity of this queue.
    fn capacity(&self) -> usize;

    /// Returns the current size of this queue.
    fn size(&self) -> usize;
}

impl<T> BufferHalf for Producer<T> {
    type Item = T;

    fn connect(&self, id: usize) {
        glommio_core::__private::spsc::producer_connect(self, id);
    }

    fn peer_id(&self) -> usize {
        glommio_core::__private::spsc::producer_peer_id(self)
    }

    fn disconnect_peer(&self) {
        glommio_core::__private::spsc::producer_disconnect_peer(self);
    }

    fn capacity(&self) -> usize {
        glommio_core::__private::spsc::producer_capacity(self)
    }

    fn size(&self) -> usize {
        glommio_core::__private::spsc::producer_size(self)
    }
}

impl<T> BufferHalf for Consumer<T> {
    type Item = T;

    fn connect(&self, id: usize) {
        glommio_core::__private::spsc::consumer_connect(self, id);
    }

    fn peer_id(&self) -> usize {
        glommio_core::__private::spsc::consumer_peer_id(self)
    }

    fn disconnect_peer(&self) {
        glommio_core::__private::spsc::consumer_disconnect_peer(self);
    }

    fn capacity(&self) -> usize {
        glommio_core::__private::spsc::consumer_capacity(self)
    }

    fn size(&self) -> usize {
        glommio_core::__private::spsc::consumer_size(self)
    }
}

/// Internal producer operations used exclusively by `shared_channel`.
pub(crate) trait ProducerInternalExt<T> {
    /// Clones this producer handle for internal connection handoff.
    ///
    /// # Safety
    ///
    /// Caller must ensure only one producer ever pushes at a time.
    unsafe fn clone_internal(&self) -> Producer<T>;

    /// Pushes `v` through a shared reference on a single-threaded executor.
    ///
    /// # Safety
    ///
    /// Caller must ensure exclusive single-thread producer access.
    unsafe fn try_push_shared(&self, v: T) -> Option<T>;

    /// Whether the producer half is marked disconnected.
    fn producer_disconnected(&self) -> bool;
}

impl<T> ProducerInternalExt<T> for Producer<T> {
    unsafe fn clone_internal(&self) -> Producer<T> {
        glommio_core::__private::spsc::clone_producer(self)
    }

    unsafe fn try_push_shared(&self, v: T) -> Option<T> {
        glommio_core::__private::spsc::producer_try_push_shared(self, v)
    }

    fn producer_disconnected(&self) -> bool {
        glommio_core::__private::spsc::producer_disconnected(self)
    }
}

/// Internal consumer operations used exclusively by `shared_channel`.
pub(crate) trait ConsumerInternalExt<T> {
    /// Clones this consumer handle for internal connection handoff.
    ///
    /// # Safety
    ///
    /// Caller must ensure only one consumer ever pops at a time.
    unsafe fn clone_internal(&self) -> Consumer<T>;

    /// Pops an element through a shared reference on a single-threaded
    /// executor.
    ///
    /// # Safety
    ///
    /// Caller must ensure exclusive single-thread consumer access.
    unsafe fn try_pop_shared(&self) -> Option<T>;
}

impl<T> ConsumerInternalExt<T> for Consumer<T> {
    unsafe fn clone_internal(&self) -> Consumer<T> {
        glommio_core::__private::spsc::clone_consumer(self)
    }

    unsafe fn try_pop_shared(&self) -> Option<T> {
        glommio_core::__private::spsc::consumer_try_pop_shared(self)
    }
}
