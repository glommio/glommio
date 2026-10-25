//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! # `glommio-core`
//!
//! OS-agnostic `#![no_std]` + `alloc` building blocks for Glommio's cooperative
//! thread-per-core runtime.
//!
//! > **Unstable `0.x` API:** This crate is extracted incrementally under
//! > [issue #281](https://github.com/glommio/glommio/issues/281) to support
//! > bare-metal, unikernel, microkernel, and deterministic simulation backends
//! > alongside Linux `glommio`. Its traits and module layout may evolve across
//! > `0.x` releases while keeping the user-facing `glommio` crate stable.

#![no_std]
#![warn(missing_docs, missing_debug_implementations, rust_2018_idioms)]
#![cfg_attr(doc, deny(rustdoc::broken_intra_doc_links))]

extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

mod byte_slice_ext;
/// OS-agnostic channel primitives (`local_channel`, `spsc_queue`, `TryRecvError`).
pub mod channels;
/// Control-theory traits and status enums shared across runtimes.
pub mod controllers;
/// Lean `no_std + alloc` error types and shared resource/queue error kinds.
pub mod error;
/// OS-agnostic `#![no_std]` + `alloc` cooperative executor engine.
pub mod executor;
mod free_list;
pub mod reactor;
mod shares;
/// Single-core `!Send` async synchronization primitives.
pub mod sync;
pub mod task;
/// Monotonic clock and timestamp traits (`MonotonicInstant`, `Clock`, `NanosInstant`).
pub mod time;
pub mod timer;

pub use crate::{
    byte_slice_ext::{ByteSliceExt, ByteSliceMutExt},
    error::{
        ExecutorErrorKind, GateError, LockError, QueueErrorKind, ResourceType, SemaphoreError,
        SendError, TimedOut,
    },
    executor::Latency,
    shares::{Shares, SharesManager},
};

/// Internal helpers consumed privately by sibling workspace crates (such as
/// `glommio`) without adding inherent items or trait impls to public types.
#[doc(hidden)]
pub mod __private {
    pub mod executor {
        pub use crate::executor::internal::{
            context_end_preempted_window, context_enter, context_get_queue, context_queues,
            context_requeue, context_tasks, context_with_cleanup, executor_finish_task_queue_run,
            executor_preempt_timer_duration, executor_run_task_queues_idle, queues_preempted_last,
            task_queue_handle, ExecutorQueues, Held, Preempted, Runnable, Scheduler, TaskQueue,
        };
    }

    pub mod free_list {
        pub use crate::free_list::{FreeList, Idx};
    }

    pub mod reactor {
        pub use crate::reactor::internal::{defer_next_react_recheck, next_latency_expiry};
    }

    pub mod spsc {
        pub use crate::channels::spsc_queue::internal::{
            clone_consumer, clone_producer, consumer_capacity, consumer_connect,
            consumer_disconnect_peer, consumer_peer_id, consumer_size, consumer_try_pop_shared,
            producer_capacity, producer_connect, producer_disconnect_peer, producer_disconnected,
            producer_peer_id, producer_size, producer_try_push_shared,
        };
    }

    pub mod wait_queue {
        pub use crate::sync::wait_queue::{wake_all, wake_each, Pick, WaitNode, WaitQueue, Wakers};
    }

    pub mod sync {
        use crate::sync::{RwLock, Semaphore};

        /// Returns the number of queued waiters on a [`Semaphore`].
        pub fn semaphore_waiters_count(semaphore: &Semaphore) -> usize {
            semaphore.waiters_count()
        }

        /// Returns the number of queued waiters on an [`RwLock`].
        pub fn rwlock_waiters_count<T>(rw: &RwLock<T>) -> usize {
            rw.waiters_count()
        }
    }

    pub mod task {
        pub use crate::task::internal::{
            spawn_local_with_hooks, spawn_local_with_hooks_unchecked, task_meta_ptr, CompactHeader,
            TaskHooks,
        };
    }

    pub mod timer {
        pub use crate::timer::internal::{timer_has_parked, timer_id, timer_set_parked};
    }
}
