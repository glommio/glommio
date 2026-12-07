//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! An executor for running async tasks.

#![deny(unsafe_code)]
#![warn(missing_docs, missing_debug_implementations)]

use crate::{
    executor::{with_executor_context, TaskQueue, TaskQueueHandle},
    task::{registry::TaskRegistry, task_impl, JoinHandle},
    Latency,
};
use std::{
    cell::RefCell,
    future::Future,
    panic::{RefUnwindSafe, UnwindSafe},
    pin::Pin,
    rc::{Rc, Weak},
    task::{Context, Poll},
};

/// A runnable future, ready for execution.
///
/// When a future is internally spawned using `task::spawn()` or
/// `task::spawn_local()`, we get back two values:
///
/// 1. an `task::Task<()>`, which we refer to as a `Runnable`
/// 2. an `task::JoinHandle<T, ()>`, which is wrapped inside a `Task<T>`
///
/// Once a `Runnable` is run, it "vanishes" and only reappears when its future
/// is woken. When it's woken up, its schedule function is called, which means
/// the `Runnable` gets pushed into a task queue in an executor.
pub(crate) type Runnable = task_impl::Task;

/// A spawned future.
///
/// Tasks are also futures themselves and yield the output of the spawned
/// future.
///
/// When a task is dropped, its gets canceled and won't be polled again. To
/// cancel a task a bit more gracefully and wait until it stops running, use the
/// [`cancel()`][Task::cancel()] method.
///
/// Tasks that panic get immediately canceled. Awaiting a canceled task also
/// causes a panic.
///
/// If a task panics, the panic will be thrown by the [`Ticker::tick()`]
/// invocation that polled it.
///
/// ```
#[must_use = "tasks get canceled when dropped, use `.detach()` to run them in the background"]
#[derive(Debug)]
pub(crate) struct Task<T>(Option<JoinHandle<T>>);

impl<T> Task<T> {
    /// Whether the task has finished or been cancelled.
    pub(crate) fn is_finished(&self) -> bool {
        self.0.as_ref().is_some_and(JoinHandle::is_finished)
    }

    /// Detaches the task to let it keep running in the background.
    pub(crate) fn detach(mut self) -> JoinHandle<T> {
        self.0.take().unwrap()
    }

    /// Moves the handle out, leaving a task whose drop does nothing.
    pub(crate) fn take(&mut self) -> Self {
        Self(self.0.take())
    }

    /// Cancels the task and drops its future before returning, unless the
    /// future is being polled right now.
    pub(crate) fn cancel_in_place(&self) {
        if let Some(handle) = &self.0 {
            handle.cancel_in_place();
        }
    }

    /// Cancels the task and waits for it to stop running.
    pub(crate) async fn cancel(self) -> Option<T> {
        let mut task = self;
        let handle = task.0.take().unwrap();
        handle.cancel();
        handle.await
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        if let Some(handle) = &self.0 {
            handle.cancel();
        }
    }
}

impl<T> Future for Task<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0.as_mut().unwrap())
            .poll(cx)
            .map(|output| output.expect("task has failed"))
    }
}

/// Shared scheduling metadata outlives queue removal without retaining its owner.
#[derive(Debug)]
pub(super) struct Scheduler {
    owner: Weak<TaskRegistry>,
    owner_id: usize,
}

impl Scheduler {
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    #[inline]
    fn schedule(&self, runnable: Runnable) {
        with_executor_context(|context| match context {
            Some(context) if context.id() == self.owner_id => {
                match context.get_queue(&TaskQueueHandle {
                    index: runnable.task_queue_index(),
                }) {
                    Some(queue) => context.schedule(queue, runnable),
                    None => context.schedule_cleanup(runnable),
                }
            }
            _ => self.schedule_inactive(runnable),
        });
    }

    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    #[cold]
    fn schedule_inactive(&self, runnable: Runnable) {
        if let Some(context) = self.owner.upgrade().and_then(|owner| owner.context()) {
            match context.get_queue(&TaskQueueHandle {
                index: runnable.task_queue_index(),
            }) {
                Some(queue) if !runnable.is_cancelled() => context.schedule(queue, runnable),
                queue => {
                    context.forget_preempted(&runnable);
                    context.with_cleanup(queue, || drop(runnable))
                }
            }
        }
    }
}

impl UnwindSafe for Scheduler {}

impl RefUnwindSafe for Scheduler {}

impl Scheduler {
    /// Creates the scheduling state shared by a queue and its tasks.
    pub(super) fn new(owner_id: usize, registry: &Rc<TaskRegistry>) -> Self {
        Self {
            owner: Rc::downgrade(registry),
            owner_id,
        }
    }

    /// Transfers the caller's scheduler reference into a new `'static` task.
    ///
    /// # Safety
    /// Internal invariant: `Scheduler` is `!Send + !Sync` and created on the
    /// owning thread of `self.owner_id`, `spawn_unchecked` verifies `registry`
    /// matches `self.owner`, and `future`, `T`, and the schedule closure
    /// (`Rc<Self>`) are all `'static`.
    #[cfg(test)]
    fn spawn<T: 'static>(
        self: Rc<Self>,
        registry: &TaskRegistry,
        tq: Rc<RefCell<TaskQueue>>,
        future: impl Future<Output = T> + 'static,
    ) -> (Runnable, JoinHandle<T>) {
        #[allow(unsafe_code)]
        unsafe {
            self.spawn_unchecked(registry, tq, future)
        }
    }

    /// Transfers the caller's scheduler reference into a new task without
    /// requiring `'static` bounds on `future` or `T`.
    ///
    /// # Safety
    /// The caller must guarantee that `future` and any stored output `T` are
    /// dropped before any non-`'static` references they capture become invalid
    /// (the schedule closure captures only `'static` `Rc<Self>`).
    #[allow(unsafe_code)]
    unsafe fn spawn_unchecked<T>(
        self: Rc<Self>,
        registry: &TaskRegistry,
        tq: Rc<RefCell<TaskQueue>>,
        future: impl Future<Output = T>,
    ) -> (Runnable, JoinHandle<T>) {
        assert!(
            std::ptr::eq(self.owner.as_ptr(), registry),
            "scheduler registry does not match owning executor"
        );
        let (latency_matters, task_queue_index) = {
            let tq = tq.borrow();
            let latency_matters = match tq.io_requirements.latency_req {
                Latency::Matters(_) => true,
                Latency::NotImportant => false,
            };
            (latency_matters, tq.index())
        };
        let owner_id = self.owner_id;
        let schedule = move |runnable: Runnable| self.schedule(runnable);

        task_impl::spawn_local_unchecked(
            owner_id,
            task_queue_index,
            registry,
            future,
            schedule,
            latency_matters,
        )
    }

    /// Spawns a task without running or scheduling it, handing back its
    /// runnable, for tests that drive the scheduler's queues by hand.
    #[cfg(test)]
    pub(crate) fn spawn_unscheduled<T: 'static>(
        self: Rc<Self>,
        registry: &TaskRegistry,
        tq: Rc<RefCell<TaskQueue>>,
        future: impl Future<Output = T> + 'static,
    ) -> (Runnable, JoinHandle<T>) {
        self.spawn(registry, tq, future)
    }

    /// Spawns a task without `'static` bounds and polls it once, returning the
    /// task and its address.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    ///
    /// # Safety
    /// The caller must guarantee that `future` and any stored output `T` are
    /// dropped before any non-`'static` references they capture become invalid.
    #[allow(unsafe_code)]
    pub(crate) unsafe fn spawn_and_run_unchecked<T>(
        self: Rc<Self>,
        registry: &TaskRegistry,
        tq: Rc<RefCell<TaskQueue>>,
        future: impl Future<Output = T>,
    ) -> (Task<T>, usize) {
        let (runnable, handle) = self.spawn_unchecked(registry, tq, future);
        let address = runnable.address();
        runnable.run();
        (Task(Some(handle)), address)
    }

    /// Spawns a task without `'static` bounds and schedules it on its queue
    /// without polling inline.
    ///
    /// # Safety
    /// The caller must guarantee that `future` and any stored output `T` are
    /// dropped before any non-`'static` references they capture become invalid.
    #[allow(unsafe_code)]
    pub(crate) unsafe fn spawn_and_schedule_unchecked<T>(
        self: Rc<Self>,
        registry: &TaskRegistry,
        tq: Rc<RefCell<TaskQueue>>,
        future: impl Future<Output = T>,
    ) -> Task<T> {
        let (runnable, handle) = self.spawn_unchecked(registry, tq, future);
        runnable.schedule();
        Task(Some(handle))
    }
}
