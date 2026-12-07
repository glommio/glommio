//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Single-allocation, `#![no_std]` + `alloc` task abstraction for cooperative
//! thread-per-core executors.
//!
//! # Spawning
//!
//! To spawn a future onto an executor, [`spawn_local`] allocates a single
//! buffer containing the task header, schedule closure, and a union of the
//! future and its output. The header tracks atomic references and intrusive
//! membership in the owning executor's pinned [`TaskRegistry`].
//!
//! Cross-core waking is parameterized by a zero-sized [`ForeignWake`] type
//! erased into the task's static vtable, so [`Task`] and [`JoinHandle`] carry
//! no generic parameter for the platform backend.
//!
//! # Cancellation
//!
//! Both [`Task`] and [`JoinHandle`] can cancel a task. When canceled, the
//! task's future is never polled again and is dropped on its owning core
//! before surviving wakers can free the allocation from any thread or core.

use core::{fmt, marker::PhantomData, task::Waker};

mod header;
mod join_handle;
mod raw;
mod registry;
mod state;
mod task_impl;
#[cfg(test)]
mod tests;
mod utils;

pub use crate::task::{
    join_handle::JoinHandle,
    registry::TaskRegistry,
    task_impl::{spawn_local, spawn_local_unchecked, Task},
};

/// Cross-core wake bridge for tasks woken or dropped outside their owning
/// executor.
///
/// Implementations are zero-sized marker types erased into each task's static
/// vtable, so [`Task`] and [`JoinHandle`] carry no generic parameter for the
/// wake backend.
///
/// # Safety
///
/// Tasks are `!Send` and mutate non-atomic state, intrusive [`TaskRegistry`]
/// links, `!Send` futures, outputs, and schedule closures whenever
/// [`ForeignWake::current_executor_id`] matches the task's owning
/// `executor_id`, even when invoked from a [`Waker`] (which is `Send + Sync`).
///
/// Implementors must uphold all of the following invariants:
///
/// 1. [`ForeignWake::current_executor_id`] must return `Some(executor_id)`
///    **only** while executing on the single thread or core that owns executor
///    `executor_id`, and never concurrently from another thread or core. Every
///    other thread or core must observe `None` or a different executor ID.
/// 2. [`ForeignWake::queue_foreign_wake`] must invoke `make_waker` at most
///    once, and only while the target executor still exists and accepts
///    foreign wakes.
/// 3. [`ForeignWake::queue_foreign_wake`] must not synchronously drop a
///    freshly created cleanup waker while continuing to accept foreign wakes
///    for the same `executor_id`, as re-entering waker drop would recurse.
/// 4. [`ForeignWake::current_executor_id`] must be a pure identity query that
///    does not reenter task operations (such as waking, canceling, running, or
///    dropping tasks or handles).
pub unsafe trait ForeignWake: 'static {
    /// Returns the identifier of the executor currently executing on this core
    /// or thread, or `None` when no executor is active.
    fn current_executor_id() -> Option<usize>;

    /// Forwards a foreign wake or cleanup notification to `executor_id`.
    ///
    /// Implementations must invoke `make_waker` at most once, and only when
    /// the target executor still exists and accepts foreign wakes. If
    /// `make_waker` is not invoked, the caller retains ownership of its task
    /// reference (on the drop path) or avoids cloning a reference (on the wake
    /// path).
    ///
    /// Implementations must not synchronously drop a freshly created cleanup
    /// waker while continuing to accept foreign wakes for the same executor,
    /// as re-entering waker drop would recurse.
    fn queue_foreign_wake(
        executor_id: usize,
        latency_matters: bool,
        make_waker: impl FnOnce() -> Waker,
    );
}

/// Optional lifecycle instrumentation hooks extending [`ForeignWake`].
///
/// Backends that do not need per-task metadata, allocation probes, or task
/// debugging scopes can use [`DefaultHooks<W>`] directly.
pub trait TaskHooks: ForeignWake {
    /// Per-task metadata stored inline in the task allocation and dropped
    /// during task destruction (potentially on a foreign thread or core).
    type Meta: Send + Sync + 'static;

    /// Guard held across metadata/header drop and deallocation during task
    /// destruction.
    type DeallocGuard;

    /// Guard held across a task operation such as polling, cancellation, or
    /// handle drop.
    type ScopeGuard;

    /// Constructs per-task metadata before allocating the task.
    fn create_meta() -> Self::Meta;

    /// Invoked after the task is initialized and inserted into its registry.
    fn on_allocate(_ptr: *const ()) {}

    /// Invoked during owner-thread cleanup when the task detaches from its
    /// registry.
    fn on_detach(_ptr: *const ()) {}

    /// Invoked immediately before dropping the task's metadata and header and
    /// freeing its allocation; the returned guard is dropped after deallocation
    /// completes.
    fn before_dealloc(_ptr: *const ()) -> Self::DeallocGuard;

    /// Enters an optional diagnostic scope for `ptr` during `op`.
    fn enter_scope(_ptr: *const (), _op: &'static str) -> Self::ScopeGuard;
}

/// Zero-overhead [`TaskHooks`] adapter used by backends that only need
/// [`ForeignWake`].
pub struct DefaultHooks<W>(PhantomData<fn() -> W>);

impl<W> fmt::Debug for DefaultHooks<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DefaultHooks").finish()
    }
}

/// # Safety
/// Delegates directly to `W: ForeignWake`, which already upholds the
/// [`ForeignWake`] safety contract.
unsafe impl<W: ForeignWake> ForeignWake for DefaultHooks<W> {
    #[inline]
    fn current_executor_id() -> Option<usize> {
        W::current_executor_id()
    }

    #[inline]
    fn queue_foreign_wake(
        executor_id: usize,
        latency_matters: bool,
        make_waker: impl FnOnce() -> Waker,
    ) {
        W::queue_foreign_wake(executor_id, latency_matters, make_waker);
    }
}

impl<W: ForeignWake> TaskHooks for DefaultHooks<W> {
    type Meta = ();
    type DeallocGuard = ();
    type ScopeGuard = ();

    #[inline]
    fn create_meta() {}

    #[inline]
    fn before_dealloc(_ptr: *const ()) {}

    #[inline(always)]
    fn enter_scope(_ptr: *const (), _op: &'static str) {}
}

/// Private items consumed by sibling workspace crates such as `glommio`.
pub(crate) mod internal {
    use super::{fmt, header::Header};
    pub use super::{
        task_impl::{spawn_local_with_hooks, spawn_local_with_hooks_unchecked},
        TaskHooks,
    };

    /// Returns a pointer to the inline [`TaskHooks::Meta`] stored inside the
    /// task allocation at `ptr`.
    ///
    /// # Safety
    /// `ptr` must point to a live task allocation whose header has not been
    /// dropped.
    pub unsafe fn task_meta_ptr(ptr: *const ()) -> *const () {
        let header = ptr as *const Header;
        ((*header).vtable.get_meta)(ptr)
    }

    /// Formats a task's compact header summary for diagnostic output.
    #[derive(Debug, Clone, Copy)]
    pub struct CompactHeader {
        ptr: *const Header,
    }

    impl CompactHeader {
        /// Creates a compact formatter wrapper for the task at `ptr`.
        ///
        /// # Safety
        /// `ptr` must point to a live task allocation whose header remains
        /// readable on the owning thread for the lifetime of the returned
        /// formatter.
        pub unsafe fn from_raw(ptr: *const ()) -> Self {
            Self {
                ptr: ptr as *const Header,
            }
        }
    }

    impl fmt::Display for CompactHeader {
        /// # Safety
        /// Internal invariant: validated by `CompactHeader::from_raw`.
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            unsafe { (*self.ptr).fmt_compact(f) }
        }
    }
}
