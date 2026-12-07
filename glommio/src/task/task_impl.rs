//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.

use core::{fmt, mem::ManuallyDrop};
#[cfg(test)]
use core::{future::Future, mem};

#[cfg(test)]
use glommio_core::__private::task::{spawn_local_with_hooks, spawn_local_with_hooks_unchecked};

#[cfg(test)]
use crate::{
    dbg_context,
    task::{registry::TaskRegistry, JoinHandle, LinuxTaskHooks},
};

/// Creates a new `'static` local task on the currently active executor.
///
/// This constructor returns a [`Task`] reference that runs the future and a
/// [`JoinHandle`] that awaits its result.
///
/// When run, the task polls `future`. When woken up, it gets scheduled for
/// running by the `schedule` function.
///
/// # Panics
///
/// Panics if `executor_id` does not match the executor currently active on
/// this thread.
///
/// [`Task`]: struct.Task.html
/// [`JoinHandle`]: struct.JoinHandle.html
#[cfg(test)]
pub(crate) fn spawn_local<F, R, S>(
    executor_id: usize,
    task_queue_index: usize,
    registry: &TaskRegistry,
    future: F,
    schedule: S,
    latency_matters: bool,
) -> (Task, JoinHandle<R>)
where
    F: Future<Output = R> + 'static,
    R: 'static,
    S: Fn(Task) + 'static,
{
    let (task, handle) = spawn_local_with_hooks::<F, R, _, LinuxTaskHooks, _>(
        executor_id,
        task_queue_index,
        registry.as_core(),
        future,
        move |inner| schedule(Task::from_core(inner)),
        latency_matters,
    );

    (Task::from_core(task), JoinHandle::from_core(handle))
}

/// Creates a new local task without requiring `'static` bounds or an active
/// matching executor in thread-local storage.
///
/// # Safety
///
/// The caller must uphold both invariants of
/// [`glommio_core::task::spawn_local_unchecked`]:
/// 1. `executor_id` must belong exclusively to the calling OS thread that owns
///    `registry`.
/// 2. `future`, any stored output `R`, and `schedule` must be dropped before
///    any non-`'static` references they capture become invalid.
#[cfg(test)]
pub(crate) unsafe fn spawn_local_unchecked<F, R, S>(
    executor_id: usize,
    task_queue_index: usize,
    registry: &TaskRegistry,
    future: F,
    schedule: S,
    latency_matters: bool,
) -> (Task, JoinHandle<R>)
where
    F: Future<Output = R>,
    S: Fn(Task),
{
    let (task, handle) = spawn_local_with_hooks_unchecked::<F, R, _, LinuxTaskHooks, _>(
        executor_id,
        task_queue_index,
        registry.as_core(),
        future,
        move |inner| schedule(Task::from_core(inner)),
        latency_matters,
    );

    (Task::from_core(task), JoinHandle::from_core(handle))
}

/// A task reference that runs its future.
///
/// At any moment in time, there is at most one [`Task`] reference associated
/// with a particular task. Running consumes the [`Task`] reference and polls
/// its internal future. If the future is still pending after getting polled,
/// the [`Task`] reference simply won't exist until a [`Waker`] notifies the
/// task. If the future completes, its result becomes available to the
/// [`JoinHandle`].
///
/// When a task is woken up, its [`Task`] reference is recreated and passed to
/// the schedule function. In most executors, scheduling simply pushes the
/// [`Task`] reference into a queue of runnable tasks.
///
/// If the [`Task`] reference is dropped without getting run, the task is
/// automatically canceled. When canceled, the task won't be scheduled again
/// even if a [`Waker`] wakes it. It is possible for the [`JoinHandle`] to
/// cancel while the [`Task`] reference exists, in which case an attempt
/// to run the task won't do anything.
///
/// [`run()`]: struct.Task.html#method.run
/// [`JoinHandle`]: struct.JoinHandle.html
/// [`Task`]: struct.Task.html
/// [`Waker`]: https://doc.rust-lang.org/std/task/struct.Waker.html
pub struct Task {
    inner: ManuallyDrop<glommio_core::task::Task>,
}

#[cfg(test)]
impl Task {
    #[inline]
    fn from_core(inner: glommio_core::task::Task) -> Self {
        Self {
            inner: ManuallyDrop::new(inner),
        }
    }

    /// Schedules the task.
    ///
    /// This is a convenience method that simply reschedules the task by passing
    /// it to its schedule function.
    ///
    /// If the task is canceled, this method won't do anything.
    ///
    /// # Safety
    /// Internal invariant: `ManuallyDrop::take` followed by `mem::forget(self)`
    /// transfers ownership of `self.inner` without running `Task::drop`.
    pub(crate) fn schedule(mut self) {
        let inner = unsafe { ManuallyDrop::take(&mut self.inner) };
        mem::forget(self);
        inner.schedule();
    }

    /// Runs the task.
    ///
    /// Returns `true` if the task was woken while running, in which case it
    /// gets rescheduled at the end of this method invocation.
    ///
    /// This method polls the task's future. If the future completes, its result
    /// will become available to the [`JoinHandle`]. And if the future is
    /// still pending, the task will have to be woken up in order to be
    /// rescheduled and run again.
    ///
    /// If the task was canceled by a [`JoinHandle`] before it gets run, then
    /// this method won't do anything.
    ///
    /// It is possible that polling the future panics, in which case the panic
    /// will be propagated into the caller. It is advised that invocations
    /// of this method are wrapped inside [`catch_unwind`]. If a panic
    /// occurs, the task is automatically canceled.
    ///
    /// [`JoinHandle`]: struct.JoinHandle.html
    /// [`catch_unwind`]: https://doc.rust-lang.org/std/panic/fn.catch_unwind.html
    ///
    /// # Safety
    /// Internal invariant: `ManuallyDrop::take` followed by `mem::forget(self)`
    /// transfers ownership of `self.inner` into the debugging context without
    /// running `Task::drop`.
    pub(crate) fn run(mut self) -> bool {
        let inner = unsafe { ManuallyDrop::take(&mut self.inner) };
        mem::forget(self);
        dbg_context!(inner.raw_ptr(), "run", inner.run())
    }
}

impl Drop for Task {
    /// # Safety
    /// Internal invariant: `self.inner` is dropped once here and never accessed
    /// again.
    fn drop(&mut self) {
        unsafe { ManuallyDrop::drop(&mut self.inner) };
    }
}

impl fmt::Debug for Task {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}
