//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Runnable task handle and `spawn_local` constructors.

use core::{fmt, future::Future, marker::PhantomData, mem, pin::Pin, ptr::NonNull};

use crate::task::{
    header::Header, internal::TaskHooks, raw::RawTask, registry::TaskRegistry, state::CLOSED,
    DefaultHooks, ForeignWake, JoinHandle,
};

/// Creates a new local task using the zero-sized [`ForeignWake`] backend `W`.
///
/// Returns a [`Task`] runnable that polls the future and a [`JoinHandle`] that
/// awaits its result. Futures of 2048 bytes or larger are automatically boxed
/// on the heap to avoid excessive stack copies during task allocation.
pub fn spawn_local<F, R, S, W, C>(
    executor_id: usize,
    task_queue_index: usize,
    registry: Pin<&TaskRegistry<C>>,
    future: F,
    schedule: S,
    latency_matters: bool,
) -> (Task, JoinHandle<R>)
where
    F: Future<Output = R>,
    S: Fn(Task),
    W: ForeignWake,
{
    spawn_local_with_hooks::<F, R, S, DefaultHooks<W>, C>(
        executor_id,
        task_queue_index,
        registry,
        future,
        schedule,
        latency_matters,
    )
}

/// Creates a new local task with custom internal [`TaskHooks`].
pub fn spawn_local_with_hooks<F, R, S, H, C>(
    executor_id: usize,
    task_queue_index: usize,
    registry: Pin<&TaskRegistry<C>>,
    future: F,
    schedule: S,
    latency_matters: bool,
) -> (Task, JoinHandle<R>)
where
    F: Future<Output = R>,
    S: Fn(Task),
    H: TaskHooks,
{
    let raw_task = if mem::size_of::<F>() >= 2048 {
        let future = alloc::boxed::Box::pin(future);
        RawTask::<_, R, S, H>::allocate(
            future,
            schedule,
            executor_id,
            task_queue_index,
            registry,
            latency_matters,
        )
    } else {
        RawTask::<_, R, S, H>::allocate(
            future,
            schedule,
            executor_id,
            task_queue_index,
            registry,
            latency_matters,
        )
    };

    let task = Task { raw_task };
    let handle = JoinHandle {
        raw_task,
        _marker: PhantomData,
    };
    H::on_allocate(raw_task.as_ptr());
    (task, handle)
}

/// A task reference that runs its future.
///
/// At any moment in time, there is at most one [`Task`] reference associated
/// with a particular task. Running consumes the [`Task`] reference and polls
/// its internal future. If the future is still pending after getting polled,
/// the [`Task`] reference simply won't exist until a [`Waker`](core::task::Waker)
/// notifies the task. If the future completes, its result becomes available to
/// the [`JoinHandle`].
///
/// When a task is woken up, its [`Task`] reference is recreated and passed to
/// the schedule function. In most executors, scheduling simply pushes the
/// [`Task`] reference into a queue of runnable tasks.
///
/// If the [`Task`] reference is dropped without getting run, the task is
/// automatically canceled. When canceled, the task won't be scheduled again
/// even if a [`Waker`](core::task::Waker) wakes it. It is possible for the
/// [`JoinHandle`] to cancel while the [`Task`] reference exists, in which case
/// an attempt to run the task won't poll its future.
pub struct Task {
    /// A pointer to the heap-allocated task.
    pub(crate) raw_task: NonNull<()>,
}

impl Task {
    /// Returns the raw task pointer identifying this task allocation.
    #[inline]
    pub fn raw_ptr(&self) -> *const () {
        self.raw_task.as_ptr()
    }

    /// Returns the task allocation's address without exposing pointer
    /// provenance.
    #[inline]
    pub fn address(&self) -> usize {
        self.raw_task.as_ptr().addr()
    }

    /// Returns the queue index used when recovering the owning executor
    /// context.
    ///
    /// # Safety
    /// Internal invariant: `raw_task` points at a live task allocation for as
    /// long as this `Task` reference exists, and `Header` is its first field.
    pub fn task_queue_index(&self) -> usize {
        let header = self.raw_task.as_ptr() as *const Header;
        unsafe { (*header).task_queue_index }
    }

    /// Whether this runnable only needs destruction rather than another poll.
    ///
    /// # Safety
    /// Internal invariant: `raw_task` points at a live task allocation on the
    /// owning core/thread.
    pub fn is_cancelled(&self) -> bool {
        unsafe { (*(self.raw_task.as_ptr() as *const Header)).state & CLOSED != 0 }
    }

    /// Cancels a queued runnable without destroying its future inline.
    ///
    /// # Safety
    /// Internal invariant: `raw_task` points at a live task allocation on the
    /// owning core/thread.
    pub fn cancel(&self) {
        let ptr = self.raw_task.as_ptr();
        let header = ptr as *const Header;
        unsafe { ((*header).vtable.cancel)(ptr) };
    }

    /// Schedules the task by passing it to its schedule closure.
    ///
    /// If the task has already completed owner cleanup, this drops the
    /// runnable reference without invoking the closure.
    ///
    /// # Safety
    /// Internal invariant: `mem::forget(self)` transfers ownership of the
    /// runnable reference to `vtable.schedule` on the owning core/thread.
    pub fn schedule(self) {
        let ptr = self.raw_task.as_ptr();
        let header = ptr as *const Header;
        mem::forget(self);

        unsafe {
            ((*header).vtable.schedule)(ptr);
        }
    }

    /// Runs the task, polling its future once.
    ///
    /// Returns `true` if the task was woken while running, in which case it
    /// gets rescheduled at the end of this method invocation.
    ///
    /// If the task was canceled by a [`JoinHandle`] before running, its future
    /// is dropped rather than polled. If polling panics, the task is
    /// automatically canceled as unwinding proceeds; callers running on
    /// unwinding targets typically wrap invocations in
    /// `std::panic::catch_unwind`.
    ///
    /// # Safety
    /// Internal invariant: `mem::forget(self)` transfers ownership of the
    /// runnable reference to `vtable.run` on the owning core/thread.
    pub fn run(self) -> bool {
        let ptr = self.raw_task.as_ptr();
        let header = ptr as *const Header;
        mem::forget(self);
        unsafe { ((*header).vtable.run)(ptr) }
    }
}

impl Drop for Task {
    /// # Safety
    /// Internal invariant: transfers ownership of the runnable reference to
    /// `vtable.drop_task` on the owning core/thread.
    fn drop(&mut self) {
        let ptr = self.raw_task.as_ptr();
        let header = ptr as *const Header;

        unsafe {
            ((*header).vtable.drop_task)(ptr);
        }
    }
}

impl fmt::Debug for Task {
    /// # Safety
    /// Internal invariant: `self` owns a live runnable reference to `raw_task`
    /// on the owning core/thread.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ptr = self.raw_task.as_ptr();
        let header = ptr as *const Header;

        f.debug_struct("Task")
            .field("header", unsafe { &(*header) })
            .finish()
    }
}
