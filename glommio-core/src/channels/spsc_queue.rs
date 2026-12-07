//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! A lock-free single-producer, single-consumer bounded ring buffer.

use alloc::{boxed::Box, format, sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    cmp, fmt, iter,
    marker::PhantomData,
    mem::MaybeUninit,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[derive(Debug)]
#[repr(align(128))]
struct ProducerCacheline {
    /// Index position of current tail
    tail: AtomicUsize,
    limit: AtomicUsize,
    /// Id == 0 : never connected
    /// Id == usize::MAX: disconnected
    consumer_id: AtomicUsize,
}

#[derive(Debug)]
#[repr(align(128))]
struct ConsumerCacheline {
    /// Index position of the current head
    head: AtomicUsize,
    /// Id == 0 : never connected
    /// Id == usize::MAX: disconnected
    producer_id: AtomicUsize,
}

#[derive(Debug)]
struct Slot<T> {
    value: UnsafeCell<MaybeUninit<T>>,
    has_value: AtomicBool,
}

/// # Safety
///
/// Access to `Slot::value` is strictly sequenced by `Slot::has_value`
/// (`Release` store after producer write / consumer read, `Acquire` load before
/// consumer read / producer write), so at most one side accesses the underlying
/// `T` at any instant and values only move across threads (`T: Send`).
unsafe impl<T: Send> Sync for Slot<T> {}

/// The internal memory buffer used by the queue.
///
/// `Buffer` holds a pointer to allocated memory which represents the bounded
/// ring buffer, as well as a head and tail `AtomicUsize` which the producer and
/// consumer use to track location in the ring.
#[repr(C)]
pub(crate) struct Buffer<T> {
    buffer_storage: Box<[Slot<T>]>,
    capacity: usize,
    mask: usize,
    lookahead: usize,

    pcache: ProducerCacheline,
    ccache: ConsumerCacheline,

    _marker: PhantomData<T>,
}

impl<T> fmt::Debug for Buffer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let head = self.ccache.head.load(Ordering::Relaxed);
        let tail = self.pcache.tail.load(Ordering::Relaxed);
        let limit = self.pcache.limit.load(Ordering::Relaxed);
        let id_to_str = |id| match id {
            0 => "not connected".into(),
            usize::MAX => "disconnected".into(),
            x => format!("{x}"),
        };

        let consumer_id = id_to_str(self.pcache.consumer_id.load(Ordering::Relaxed));
        let producer_id = id_to_str(self.ccache.producer_id.load(Ordering::Relaxed));

        f.debug_struct("SPSC Buffer")
            .field("capacity:", &self.capacity)
            .field("consumer_head:", &head)
            .field("producer_tail:", &tail)
            .field("lookahead_limit:", &limit)
            .field("consumer_id:", &consumer_id)
            .field("producer_id:", &producer_id)
            .finish()
    }
}

/// # Safety
///
/// The buffer is shared between the producer and consumer threads, but a value
/// only ever moves through it, in on one side and out on the other, and no
/// shared reference to a stored `T` is handed out. Synchronization via atomic
/// `Slot::has_value`, `head`, and `tail` requires `T: Send` and not `T: Sync`.
unsafe impl<T: Send> Sync for Buffer<T> {}

/// A handle to the queue which allows consuming values from the buffer.
///
/// # SPSC Guarantee
///
/// This type does NOT implement `Clone`. The queue is designed as a
/// Single-Producer-Single-Consumer (SPSC) queue, and allowing multiple
/// consumers would violate memory safety guarantees.
///
/// Cloning the consumer would allow multiple threads to concurrently call
/// `try_pop()`, which uses `Ordering::Relaxed` and assumes exclusive access.
/// This can lead to:
/// - Multiple consumers reading the same value from the queue
/// - Double-free when both consumers drop the same value
/// - Heap corruption and undefined behavior
///
/// See issue #700 for details.
pub struct Consumer<T> {
    pub(crate) buffer: Arc<Buffer<T>>,
}

/// A handle to the queue which allows adding values onto the buffer.
///
/// # SPSC Guarantee
///
/// This type does NOT implement `Clone`. The queue is designed as a
/// Single-Producer-Single-Consumer (SPSC) queue, and allowing multiple
/// producers would violate memory safety guarantees.
///
/// Cloning the producer would allow multiple threads to concurrently call
/// `try_push()`, which uses `Ordering::Relaxed` and assumes exclusive access.
/// This can lead to:
/// - Multiple producers writing to the same slot
/// - Values being overwritten without being dropped (memory leak)
/// - Lost updates and data corruption
///
/// See issue #700 for details.
pub struct Producer<T> {
    pub(crate) buffer: Arc<Buffer<T>>,
}

impl<T> fmt::Debug for Consumer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Consumer {:?}", self.buffer)
    }
}

impl<T> fmt::Debug for Producer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Producer {:?}", self.buffer)
    }
}

impl<T> Buffer<T> {
    /// Attempt to pop a value off the buffer.
    ///
    /// If the buffer is empty, this method will not block. Instead, it will
    /// return `None` signifying the buffer was empty. The caller may then
    /// decide what to do next (e.g. spin-wait, sleep, process something
    /// else, etc.)
    ///
    /// # Safety
    ///
    /// Must only be called by the single active consumer (never concurrently
    /// from multiple threads or re-entrantly on the same consumer). Once
    /// `slot.has_value` is observed `true` with `Acquire`, the producer has
    /// finished writing `slot.value` and will not overwrite it until
    /// `slot.has_value` is cleared with `Release`.
    pub(crate) unsafe fn try_pop(&self) -> Option<T> {
        let head = self.ccache.head.load(Ordering::Relaxed);
        let slot = &self.buffer_storage[head & self.mask];
        if !slot.has_value.load(Ordering::Acquire) {
            return None;
        }
        let v = Some(slot.value.get().read().assume_init());
        slot.has_value.store(false, Ordering::Release);
        self.ccache
            .head
            .store(head.wrapping_add(1), Ordering::Release);
        v
    }

    /// Attempt to push a value onto the buffer.
    ///
    /// If the buffer is full, this method will not block. Instead, it will
    /// return `Some(v)`, where `v` was the value attempting to be pushed
    /// onto the buffer. If the value was successfully pushed onto the
    /// buffer, `None` will be returned signifying success.
    ///
    /// # Safety
    ///
    /// Must only be called by the single active producer (never concurrently
    /// from multiple threads or re-entrantly on the same producer). Once
    /// `slot.has_value` is observed `false` with `Acquire` (either at `tail` or
    /// previously at `limit`), the consumer has finished reading `slot.value`
    /// and will not read it again until `slot.has_value` is set to `true` with
    /// `Release`.
    pub(crate) unsafe fn try_push(&self, v: T) -> Option<T> {
        if self.consumer_disconnected() {
            return Some(v);
        }

        let tail = self.pcache.tail.load(Ordering::Relaxed);
        let limit = self.pcache.limit.load(Ordering::Relaxed);

        if tail == limit {
            let idx = tail.wrapping_add(self.lookahead);
            let slot = &self.buffer_storage[idx & self.mask];
            if !slot.has_value.load(Ordering::Acquire) {
                self.pcache.limit.store(idx, Ordering::Relaxed);
            } else {
                let slot: &Slot<T> = &self.buffer_storage[tail & self.mask];
                if slot.has_value.load(Ordering::Acquire) {
                    return Some(v);
                }
                self.pcache
                    .limit
                    .store(tail.wrapping_add(1), Ordering::Relaxed);
            }
        }

        let slot = &self.buffer_storage[tail & self.mask];
        slot.value.get().write(MaybeUninit::new(v));
        slot.has_value.store(true, Ordering::Release);
        self.pcache
            .tail
            .store(tail.wrapping_add(1), Ordering::Release);
        None
    }

    /// Disconnects the consumer, and returns whether it was already
    /// disconnected.
    pub(crate) fn disconnect_consumer(&self) -> bool {
        self.pcache.consumer_id.swap(usize::MAX, Ordering::Release) == usize::MAX
    }

    /// Disconnects the producer, and returns whether it was already
    /// disconnected.
    pub(crate) fn disconnect_producer(&self) -> bool {
        self.ccache.producer_id.swap(usize::MAX, Ordering::Release) == usize::MAX
    }

    /// Returns whether the producer is disconnected.
    pub(crate) fn producer_disconnected(&self) -> bool {
        self.ccache.producer_id.load(Ordering::Acquire) == usize::MAX
    }

    /// Returns whether the consumer is disconnected.
    pub(crate) fn consumer_disconnected(&self) -> bool {
        self.pcache.consumer_id.load(Ordering::Acquire) == usize::MAX
    }

    /// Returns the total capacity of the ring buffer.
    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the current size of the queue.
    ///
    /// This value represents the current size of the queue. This value can be
    /// from `0..=capacity` inclusive.
    ///
    /// `head` and `tail` run free and wrap, so the distance is taken modulo
    /// the word. Both are stored with `Release` after the slot they cover, so
    /// a side that reads a moved index here also sees that slot's flag, and a
    /// size that promises room or a value is one `try_push` or `try_pop` will
    /// find.
    pub(crate) fn size(&self) -> usize {
        cmp::min(
            self.capacity,
            self.pcache
                .tail
                .load(Ordering::Acquire)
                .wrapping_sub(self.ccache.head.load(Ordering::Acquire)),
        )
    }

    /// Publishes the producer's executor identifier.
    pub(crate) fn connect_producer(&self, id: usize) {
        assert_ne!(id, 0);
        assert_ne!(id, usize::MAX);
        self.ccache.producer_id.store(id, Ordering::Release);
    }

    /// Publishes the consumer's executor identifier.
    pub(crate) fn connect_consumer(&self, id: usize) {
        assert_ne!(id, 0);
        assert_ne!(id, usize::MAX);
        self.pcache.consumer_id.store(id, Ordering::Release);
    }

    /// Reads the consumer's executor identifier.
    pub(crate) fn consumer_id(&self) -> usize {
        self.pcache.consumer_id.load(Ordering::Acquire)
    }

    /// Reads the producer's executor identifier.
    pub(crate) fn producer_id(&self) -> usize {
        self.ccache.producer_id.load(Ordering::Acquire)
    }
}

/// Handles deallocation of heap memory when the buffer is dropped.
impl<T> Drop for Buffer<T> {
    /// Pops and drops any remaining values in the queue.
    ///
    /// # Safety
    ///
    /// `Drop::drop` takes `&mut self` after the final `Arc<Buffer<T>>` handle
    /// has been dropped, so no concurrent producer or consumer exists.
    fn drop(&mut self) {
        while unsafe { self.try_pop() }.is_some() {}
    }
}

/// Creates a new `spsc_queue` returning its producer and consumer endpoints.
pub fn make<T: Send>(capacity: usize) -> (Producer<T>, Consumer<T>) {
    inner_make(capacity, 0)
}

const MAX_LOOKAHEAD: usize = 1 << 12;

fn inner_make<T>(capacity: usize, initial_value: usize) -> (Producer<T>, Consumer<T>) {
    let capacity = capacity.next_power_of_two();
    let buffer_storage = allocate_buffer::<T>(capacity);
    let buf = Arc::new(Buffer {
        buffer_storage,
        capacity,
        mask: capacity - 1,
        lookahead: (capacity / 4).clamp(1, MAX_LOOKAHEAD),
        pcache: ProducerCacheline {
            tail: AtomicUsize::new(initial_value),
            limit: AtomicUsize::new(initial_value),
            consumer_id: AtomicUsize::new(0),
        },
        ccache: ConsumerCacheline {
            head: AtomicUsize::new(initial_value),
            producer_id: AtomicUsize::new(0),
        },
        _marker: PhantomData,
    });
    (
        Producer {
            buffer: buf.clone(),
        },
        Consumer { buffer: buf },
    )
}

fn allocate_buffer<T>(capacity: usize) -> Box<[Slot<T>]> {
    iter::repeat_with(|| Slot {
        value: UnsafeCell::new(MaybeUninit::uninit()),
        has_value: AtomicBool::new(false),
    })
    .take(capacity)
    .collect::<Vec<_>>()
    .into_boxed_slice()
}

impl<T> Producer<T> {
    /// Attempt to push a value onto the buffer.
    ///
    /// This method does not block. If the queue is not full, the value will be
    /// added to the queue and the method will return `None`, signifying
    /// success. If the queue is full, this method will return `Some(v)`,
    /// where `v` is your original value.
    ///
    /// Takes `&mut self` so that the one producer cannot push from two
    /// threads at once through a shared reference.
    ///
    /// # Safety
    ///
    /// `&mut self` guarantees exclusive producer access for the duration of
    /// `Buffer::try_push`.
    #[must_use = "a full queue hands the value back, and dropping it loses the value"]
    pub fn try_push(&mut self, v: T) -> Option<T> {
        unsafe { (*self.buffer).try_push(v) }
    }

    /// Disconnects the producer, signaling to the consumer that no new values
    /// are going to be produced.
    ///
    /// Returns the buffer status before the disconnect
    pub fn disconnect(&self) -> bool {
        (*self.buffer).disconnect_producer()
    }

    /// Whether the associated consumer is disconnected.
    pub fn consumer_disconnected(&self) -> bool {
        (*self.buffer).consumer_disconnected()
    }

    /// Returns the available space in the queue.
    ///
    /// This value represents the number of items that can be pushed onto the
    /// queue before it becomes full.
    pub fn free_space(&self) -> usize {
        self.buffer.capacity() - self.buffer.size()
    }
}

impl<T> Consumer<T> {
    /// Disconnects the consumer, signaling to the producer that no new values
    /// are going to be consumed. After this is done, any attempt on the
    /// producer to `try_push` should fail.
    ///
    /// Returns the buffer status before the disconnect.
    pub fn disconnect(&self) -> bool {
        (*self.buffer).disconnect_consumer()
    }

    /// Whether the associated producer is disconnected.
    pub fn producer_disconnected(&self) -> bool {
        (*self.buffer).producer_disconnected()
    }

    /// Attempt to pop a value off the queue.
    ///
    /// This method does not block. If the queue is empty, the method will
    /// return `None`. If there is a value available, the method will
    /// return `Some(v)`, where `v` is the value being popped off the queue.
    ///
    /// Takes `&mut self` so that the one consumer cannot pop from two
    /// threads at once through a shared reference, which could hand the same
    /// value out twice:
    ///
    /// ```compile_fail,E0596
    /// let (_producer, consumer) = glommio_core::channels::spsc_queue::make::<u32>(1);
    /// let shared = &consumer;
    /// shared.try_pop();
    /// ```
    ///
    /// # Safety
    ///
    /// `&mut self` guarantees exclusive consumer access for the duration of
    /// `Buffer::try_pop`.
    pub fn try_pop(&mut self) -> Option<T> {
        unsafe { (*self.buffer).try_pop() }
    }
}

/// Internal helpers for higher-level channels built on [`Producer`] and
/// [`Consumer`] (such as `glommio::channels::shared_channel`) without adding
/// inherent methods or trait impls to the public SPSC handle types.
pub(crate) mod internal {
    use super::{Consumer, Producer};

    /// Clones a [`Producer`] handle for internal handoff.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that only one `Producer` handle ever invokes
    /// push operations at a time (no concurrent or overlapping producer writes).
    pub unsafe fn clone_producer<T>(producer: &Producer<T>) -> Producer<T> {
        Producer {
            buffer: producer.buffer.clone(),
        }
    }

    /// Clones a [`Consumer`] handle for internal handoff.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that only one `Consumer` handle ever invokes
    /// pop operations at a time (no concurrent or overlapping consumer reads).
    pub unsafe fn clone_consumer<T>(consumer: &Consumer<T>) -> Consumer<T> {
        Consumer {
            buffer: consumer.buffer.clone(),
        }
    }

    /// Pushes `v` through a shared `&Producer<T>` reference on a single-threaded
    /// executor.
    ///
    /// # Safety
    ///
    /// The caller must guarantee exclusive single-thread producer access with no
    /// concurrent or re-entrant `try_push` calls on this queue.
    pub unsafe fn producer_try_push_shared<T>(producer: &Producer<T>, v: T) -> Option<T> {
        producer.buffer.try_push(v)
    }

    /// Pops an element through a shared `&Consumer<T>` reference on a
    /// single-threaded executor.
    ///
    /// # Safety
    ///
    /// The caller must guarantee exclusive single-thread consumer access with no
    /// concurrent or re-entrant `try_pop` calls on this queue.
    pub unsafe fn consumer_try_pop_shared<T>(consumer: &Consumer<T>) -> Option<T> {
        consumer.buffer.try_pop()
    }

    /// Publishes the producer's executor identifier.
    pub fn producer_connect<T>(producer: &Producer<T>, id: usize) {
        producer.buffer.connect_producer(id);
    }

    /// Publishes the consumer's executor identifier.
    pub fn consumer_connect<T>(consumer: &Consumer<T>, id: usize) {
        consumer.buffer.connect_consumer(id);
    }

    /// Reads the consumer's executor identifier seen by the producer.
    pub fn producer_peer_id<T>(producer: &Producer<T>) -> usize {
        producer.buffer.consumer_id()
    }

    /// Reads the producer's executor identifier seen by the consumer.
    pub fn consumer_peer_id<T>(consumer: &Consumer<T>) -> usize {
        consumer.buffer.producer_id()
    }

    /// Marks the consumer disconnected from the producer side.
    pub fn producer_disconnect_peer<T>(producer: &Producer<T>) {
        producer.buffer.disconnect_consumer();
    }

    /// Marks the producer disconnected from the consumer side.
    pub fn consumer_disconnect_peer<T>(consumer: &Consumer<T>) {
        consumer.buffer.disconnect_producer();
    }

    /// Returns the total capacity of the producer's ring buffer.
    pub fn producer_capacity<T>(producer: &Producer<T>) -> usize {
        producer.buffer.capacity()
    }

    /// Returns the total capacity of the consumer's ring buffer.
    pub fn consumer_capacity<T>(consumer: &Consumer<T>) -> usize {
        consumer.buffer.capacity()
    }

    /// Returns the current item count of the producer's ring buffer.
    pub fn producer_size<T>(producer: &Producer<T>) -> usize {
        producer.buffer.size()
    }

    /// Returns the current item count of the consumer's ring buffer.
    pub fn consumer_size<T>(consumer: &Consumer<T>) -> usize {
        consumer.buffer.size()
    }

    /// Returns whether the producer half is marked disconnected.
    pub fn producer_disconnected<T>(producer: &Producer<T>) -> bool {
        producer.buffer.producer_disconnected()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_try_push() {
        let (mut p, _) = super::make(10);

        assert_eq!(p.buffer.capacity(), 16);

        for i in 0..16 {
            assert!(p.try_push(i).is_none());
            assert_eq!(p.buffer.size(), i + 1);
        }

        match p.try_push(16) {
            Some(v) => {
                assert_eq!(v, 16);
            }
            None => unreachable!("Queue should not have accepted another write!"),
        }
    }

    #[test]
    fn test_try_poll() {
        let (mut p, mut c) = super::make(10);

        if c.try_pop().is_some() {
            unreachable!("Queue was empty but a value was read!")
        }

        assert!(p.try_push(123).is_none());

        match c.try_pop() {
            Some(v) => assert_eq!(v, 123),
            None => unreachable!("Queue was not empty but poll() returned nothing!"),
        }

        if c.try_pop().is_some() {
            unreachable!("Queue was empty but a value was read!")
        }
    }

    #[test]
    fn test_threaded() {
        let (mut p, mut c) = super::make(500);

        thread::spawn(move || {
            for i in 0..100000 {
                loop {
                    if p.try_push(i).is_none() {
                        break;
                    }
                }
            }
        });

        for i in 0..100000 {
            loop {
                if let Some(t) = c.try_pop() {
                    assert!(t == i);
                    break;
                }
            }
        }
    }

    #[test]
    fn test_wrap() {
        let (mut p, mut c) = super::inner_make(10, usize::MAX - 1);

        for i in 0..10 {
            assert!(p.try_push(i).is_none());
        }
        assert_eq!(p.buffer.size(), 10, "the indices wrapped, the size did not");
        assert_eq!(p.free_space(), p.buffer.capacity() - 10);

        for i in 0..10 {
            assert_eq!(c.try_pop(), Some(i));
        }
    }

    fn assert_send_sync<T: Send + Sync>() {}
    #[test]
    fn producer_consumer_are_send() {
        assert_send_sync::<Producer<u32>>();
        assert_send_sync::<Consumer<u32>>();
    }

    /// Values only move through the queue, never shared, so a value that is
    /// `Send` but not `Sync` can cross it.
    #[test]
    fn values_need_only_be_send() {
        assert_send_sync::<Producer<core::cell::Cell<u32>>>();
        assert_send_sync::<Consumer<core::cell::Cell<u32>>>();
    }
}
