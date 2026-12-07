//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Heap-allocated task header shared across owner-thread execution and foreign
//! waker references.

use core::{
    cell::Cell,
    fmt,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    task::Waker,
};

use crate::task::{raw::TaskVTable, state::*, utils::abort_on_panic};

pub(crate) type RefCount = i32;
pub(crate) type AtomicRefCount = AtomicI32;

/// The header stored right at the beginning of every heap-allocated task.
pub(crate) struct Header {
    /// ID of the executor to which the task belongs (the executor on which it
    /// was spawned).
    ///
    /// Deliberately stored as an integer ID rather than an owned notifier
    /// handle so spawning requires no global synchronization and surviving
    /// wakers cannot pin backend notification resources past executor shutdown.
    pub(crate) executor_id: usize,

    /// Index used to locate the task queue in its owning executor context.
    pub(crate) task_queue_index: usize,

    /// Current local state bitflags of the task.
    pub(crate) state: u8,

    /// Whether waking this task requires low-latency foreign notification.
    pub(crate) latency_matters: bool,

    /// Counts the registry, handle, runnable, wakers, and temporary callback
    /// guards. Only the last release may destroy the allocation.
    pub(crate) references: AtomicRefCount,

    /// Whether a waker may still request execution. Foreign threads only access
    /// this flag, the reference count, and immutable header fields.
    pub(crate) active: AtomicBool,

    /// Points to the registry head or the preceding task's `next` field. A null
    /// link means unregistered. The registry reference remains counted until
    /// owner cleanup finishes, including after unlinking during shutdown.
    pub(crate) prev_link: *mut *mut Header,
    pub(crate) next: *mut Header,

    /// Protects the schedule closure from destruction during its invocation or
    /// reentrant owner cleanup.
    pub(crate) scheduling: bool,

    /// The task currently blocked awaiting this task's [`JoinHandle`](super::JoinHandle).
    ///
    /// This waker is notified once the task completes or is closed.
    pub(crate) awaiter: Cell<Option<Waker>>,

    /// Static virtual table containing type-erased task operations and runtime
    /// wake hooks.
    pub(crate) vtable: &'static TaskVTable,
}

impl Header {
    /// Notifies the awaiter blocked on this task.
    ///
    /// If the awaiter is the same as `current`, it will not be notified. A
    /// safeguard against panics is in place because waking can panic.
    #[inline]
    pub(crate) fn notify(awaiter: &Cell<Option<Waker>>, current: Option<&Waker>) {
        let waker = awaiter.take();

        if let Some(w) = waker {
            abort_on_panic(|| match current {
                None => w.wake(),
                Some(c) if !w.will_wake(c) => w.wake(),
                Some(_) => {}
            });
        }
    }

    /// Registers a new awaiter blocked on this task.
    ///
    /// Called when [`JoinHandle`](super::JoinHandle) is polled before the task
    /// has finished. No exclusive header borrow is held across user-provided
    /// waker callbacks.
    #[inline]
    pub(crate) fn register(awaiter: &Cell<Option<Waker>>, waker: &Waker) {
        abort_on_panic(|| {
            let waker = waker.clone();
            let previous = awaiter.replace(Some(waker));
            drop(previous);
        });
    }

    /// Formats a compact one-line summary of the task header for diagnostic
    /// tooling.
    pub(crate) fn fmt_compact(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state;

        macro_rules! flag {
            ($flag:tt) => {
                if state & $flag != 0 {
                    stringify!($flag)
                } else {
                    ""
                }
            };
        }

        write!(
            f,
            "thread:{}|{:>9}|{:>7}|{:>9}|{:>6}|{:>6}|refs:{}",
            self.executor_id,
            flag!(SCHEDULED),
            flag!(RUNNING),
            flag!(COMPLETED),
            flag!(CLOSED),
            flag!(HANDLE),
            self.references.load(Ordering::Relaxed)
        )
    }
}

/// Point-in-time diagnostic copy of a [`Header`]'s fields.
///
/// Capturing the fields through a raw pointer after calling
/// `vtable.current_executor_id` ensures no `&Header` reference is held across
/// backend code.
pub(crate) struct HeaderSnapshot {
    ptr: *const Header,
    current_thread_id: usize,
    executor_id: usize,
    state: u8,
    refcount: RefCount,
}

impl Header {
    /// Captures a diagnostic snapshot of `header` without holding `&Header`
    /// across `vtable.current_executor_id`.
    ///
    /// # Safety
    /// `header` must point to a live [`Header`] on the owning core/thread.
    pub(crate) unsafe fn snapshot(header: *const Header) -> HeaderSnapshot {
        let current_executor_id = (*header).vtable.current_executor_id;
        let current_thread_id = current_executor_id().unwrap_or(usize::MAX);
        HeaderSnapshot {
            ptr: header,
            current_thread_id,
            executor_id: (*header).executor_id,
            state: (*header).state,
            refcount: (*header).references.load(Ordering::Relaxed),
        }
    }
}

impl fmt::Debug for HeaderSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Header")
            .field("ptr", &self.ptr)
            .field("current_thread_id", &self.current_thread_id)
            .field("thread_id", &self.executor_id)
            .field("scheduled", &(self.state & SCHEDULED != 0))
            .field("running", &(self.state & RUNNING != 0))
            .field("completed", &(self.state & COMPLETED != 0))
            .field("closed", &(self.state & CLOSED != 0))
            .field("handle", &(self.state & HANDLE != 0))
            .field("refcount", &self.refcount)
            .finish()
    }
}
