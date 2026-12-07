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

/// Creates a new `'static` local task using the zero-sized [`ForeignWake`]
/// backend `W`.
///
/// Returns a [`Task`] runnable that polls the future and a [`JoinHandle`] that
/// awaits its result. Futures of 2048 bytes or larger are automatically boxed
/// on the heap to avoid excessive stack copies during task allocation.
///
/// # Panics
///
/// Panics if `W::current_executor_id()` does not return `Some(executor_id)`.
/// Passing an `executor_id` owned by another thread would allow that thread to
/// execute `!Send` local wake and cleanup paths; use [`spawn_local_unchecked`]
/// when spawning onto an executor that is not currently active on this thread.
///
/// Non-`'static` futures, outputs, or schedule closures are rejected at compile
/// time; use [`spawn_local_unchecked`] for scoped tasks whose lifetime is
/// externally bounded:
///
/// ```compile_fail
/// use core::{pin::pin, task::Waker};
/// use glommio_core::task::{spawn_local, ForeignWake, TaskRegistry};
///
/// struct DummyWake;
/// unsafe impl ForeignWake for DummyWake {
///     fn current_executor_id() -> Option<usize> {
///         None
///     }
///     fn queue_foreign_wake(_: usize, _: bool, _: impl FnOnce() -> Waker) {}
/// }
///
/// let registry = pin!(TaskRegistry::<()>::default());
/// let local = 42u32;
/// let borrowed = &local;
/// let _ = spawn_local::<_, _, _, DummyWake, _>(
///     0,
///     0,
///     registry.as_ref(),
///     async move { *borrowed },
///     drop,
///     false,
/// );
/// ```
pub fn spawn_local<F, R, S, W, C>(
    executor_id: usize,
    task_queue_index: usize,
    registry: Pin<&TaskRegistry<C>>,
    future: F,
    schedule: S,
    latency_matters: bool,
) -> (Task, JoinHandle<R>)
where
    F: Future<Output = R> + 'static,
    R: 'static,
    S: Fn(Task) + 'static,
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

/// Creates a new local task without requiring `'static` bounds on `F`, `R`, or
/// `S`, and without requiring `executor_id` to be currently active on this
/// thread.
///
/// # Safety
///
/// Callers must uphold both of the following invariants:
///
/// 1. **Owning executor identity:** `executor_id` must identify the single
///    thread or core that owns `registry` and on which the returned [`Task`],
///    [`JoinHandle`], and owner cleanup will run — never an executor owned by
///    another thread or core.
/// 2. **Borrowed lifetimes:** Because [`Task`] and [`JoinHandle`] type-erase
///    `F`, `R`, and `S`, the caller must guarantee that the task's future, any
///    stored output `R`, and its `schedule` closure are completely dropped
///    before any non-`'static` references captured by `F`, `R`, or `S` become
///    invalid. In particular, before those borrows expire, the task must
///    either:
///    - run to completion and have its [`JoinHandle`] awaited or dropped, or
///    - be canceled and complete owner cleanup (for example by running or
///      dropping the cleanup runnable that cancellation queues, or by shutting
///      down and draining its owning [`TaskRegistry`]).
///      [`JoinHandle::cancel_in_place`] drops the future (unless it is being
///      polled) and may queue that cleanup runnable, but it does not drop the
///      schedule closure.
///
/// Once owner cleanup has dropped `F`, `R`, and `S`, surviving [`Waker`]s may
/// safely outlive those borrows and free the remaining header allocation from
/// any thread or core.
///
/// [`Waker`]: core::task::Waker
pub unsafe fn spawn_local_unchecked<F, R, S, W, C>(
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
    unsafe {
        spawn_local_with_hooks_unchecked::<F, R, S, DefaultHooks<W>, C>(
            executor_id,
            task_queue_index,
            registry,
            future,
            schedule,
            latency_matters,
        )
    }
}

/// Creates a new `'static` local task with custom internal [`TaskHooks`].
///
/// # Panics
///
/// Panics if `H::current_executor_id()` does not return `Some(executor_id)`.
/// Use [`spawn_local_with_hooks_unchecked`] when spawning onto an executor that
/// is not currently active on this thread.
///
/// # Safety
/// Internal invariant: verifying `H::current_executor_id() == Some(executor_id)`
/// proves by [`ForeignWake`]'s safety contract that the calling thread owns
/// `executor_id`, and the `'static` bounds on `F`, `R`, and `S` trivially
/// satisfy [`spawn_local_with_hooks_unchecked`]'s lifetime contract.
pub fn spawn_local_with_hooks<F, R, S, H, C>(
    executor_id: usize,
    task_queue_index: usize,
    registry: Pin<&TaskRegistry<C>>,
    future: F,
    schedule: S,
    latency_matters: bool,
) -> (Task, JoinHandle<R>)
where
    F: Future<Output = R> + 'static,
    R: 'static,
    S: Fn(Task) + 'static,
    H: TaskHooks,
{
    assert_eq!(
        H::current_executor_id(),
        Some(executor_id),
        "safe spawn_local requires executor_id to match the active executor on this thread; \
         use spawn_local_unchecked when spawning without an active executor"
    );
    unsafe {
        spawn_local_with_hooks_unchecked::<F, R, S, H, C>(
            executor_id,
            task_queue_index,
            registry,
            future,
            schedule,
            latency_matters,
        )
    }
}

/// Creates a new local task with custom internal [`TaskHooks`] and without
/// requiring `'static` bounds or an active matching executor on this thread.
///
/// # Safety
/// The caller must uphold both invariants documented on
/// [`spawn_local_unchecked`]: `executor_id` must belong exclusively to the
/// calling thread/core owning `registry`, and `future`, any stored output `R`,
/// and `schedule` must be dropped before any non-`'static` references they
/// capture become invalid.
pub unsafe fn spawn_local_with_hooks_unchecked<F, R, S, H, C>(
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
        unsafe {
            RawTask::<_, R, S, H>::allocate(
                future,
                schedule,
                executor_id,
                task_queue_index,
                registry,
                latency_matters,
            )
        }
    } else {
        unsafe {
            RawTask::<_, R, S, H>::allocate(
                future,
                schedule,
                executor_id,
                task_queue_index,
                registry,
                latency_matters,
            )
        }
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
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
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
        let snapshot = unsafe { Header::snapshot(header) };

        f.debug_struct("Task").field("header", &snapshot).finish()
    }
}
