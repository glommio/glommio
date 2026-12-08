//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Task handles and per-queue scheduler for cooperative single-core execution.

#![deny(unsafe_code)]
#![warn(missing_docs, missing_debug_implementations)]

use alloc::rc::{Rc, Weak};
use core::{
    cell::{Cell, RefCell},
    fmt,
    future::Future,
    panic::{RefUnwindSafe, UnwindSafe},
    pin::Pin,
    task::{Context, Poll},
};

use crate::{
    executor::{
        context::{CoreContext, CoreTaskRegistry},
        queue::TaskQueue,
        ExecutorBackend, Latency, TaskQueueHandle,
    },
    task::{
        internal::{spawn_local_with_hooks_unchecked, TaskHooks},
        JoinHandle,
    },
};

/// A runnable future, ready for execution.
pub type Runnable = crate::task::Task;

/// A spawned future owned by a [`CoreExecutor`](super::CoreExecutor).
///
/// Tasks are also futures themselves and yield the output of the spawned
/// future. When dropped, the task is canceled and won't be polled again.
#[must_use = "tasks get canceled when dropped, use `.detach()` to run them in the background"]
#[derive(Debug)]
pub struct Task<T>(Option<JoinHandle<T>>);

impl<T> Task<T> {
    /// Whether the task has finished or been cancelled.
    pub fn is_finished(&self) -> bool {
        self.0.as_ref().is_some_and(JoinHandle::is_finished)
    }

    /// Detaches the task to let it keep running in the background.
    pub fn detach(mut self) -> JoinHandle<T> {
        self.0.take().unwrap()
    }

    /// Moves the handle out, leaving a task whose drop does nothing.
    pub fn take(&mut self) -> Self {
        Self(self.0.take())
    }

    /// Cancels the task and drops its future before returning, unless the
    /// future is being polled right now.
    pub fn cancel_in_place(&self) {
        if let Some(handle) = &self.0 {
            handle.cancel_in_place();
        }
    }

    /// Cancels the task and waits for it to stop running.
    pub async fn cancel(self) -> Option<T> {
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
pub struct Scheduler<B: ExecutorBackend> {
    owner: Weak<CoreTaskRegistry<B>>,
    owner_id: usize,
    /// Number of tasks belonging to this queue whose `schedule` closure has
    /// not yet been dropped by owner cleanup.
    live_tasks: Cell<usize>,
}

/// Accounts for one live task owned by a [`Scheduler`] until owner cleanup
/// drops the task's `schedule` closure on the owning executor thread.
struct LiveTaskGuard<B: ExecutorBackend>(Rc<Scheduler<B>>);

impl<B: ExecutorBackend> LiveTaskGuard<B> {
    fn new(scheduler: Rc<Scheduler<B>>) -> Self {
        let count = scheduler
            .live_tasks
            .get()
            .checked_add(1)
            .expect("live task count overflow");
        scheduler.live_tasks.set(count);
        Self(scheduler)
    }
}

impl<B: ExecutorBackend> Drop for LiveTaskGuard<B> {
    fn drop(&mut self) {
        let count = self.0.live_tasks.get();
        debug_assert!(count > 0);
        self.0.live_tasks.set(count - 1);
    }
}

impl<B: ExecutorBackend> fmt::Debug for Scheduler<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scheduler")
            .field("owner_id", &self.owner_id)
            .field("live_tasks", &self.live_tasks.get())
            .finish_non_exhaustive()
    }
}

impl<B: ExecutorBackend> Scheduler<B> {
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    #[inline]
    fn schedule(&self, runnable: Runnable) {
        CoreContext::<B>::with_optional(|context| match context {
            Some(context) if context.id() == self.owner_id => {
                match context.get_queue(&TaskQueueHandle::from_index(runnable.task_queue_index())) {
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
            match context.get_queue(&TaskQueueHandle::from_index(runnable.task_queue_index())) {
                Some(queue) if !runnable.is_cancelled() => context.schedule(queue, runnable),
                queue => {
                    context.forget_preempted(&runnable);
                    context.with_cleanup(queue, || drop(runnable))
                }
            }
        }
    }
}

impl<B: ExecutorBackend> UnwindSafe for Scheduler<B> {}

impl<B: ExecutorBackend> RefUnwindSafe for Scheduler<B> {}

impl<B: ExecutorBackend> Scheduler<B> {
    /// Creates the scheduling state shared by a queue and its tasks.
    pub(crate) fn new(owner_id: usize, registry: &Rc<CoreTaskRegistry<B>>) -> Self {
        Self {
            owner: Rc::downgrade(registry),
            owner_id,
            live_tasks: Cell::new(0),
        }
    }

    /// Returns the number of live tasks currently associated with this
    /// queue's scheduler.
    #[inline]
    pub(crate) fn live_tasks(&self) -> usize {
        self.live_tasks.get()
    }

    /// Transfers the caller's scheduler reference into a new `'static` task.
    ///
    /// # Safety
    /// Internal invariant: `Scheduler` is `!Send + !Sync` and created on the
    /// owning thread/core of `self.owner_id`, `spawn_unchecked` verifies
    /// `registry` matches `self.owner`, and `future`, `T`, and the schedule
    /// closure (`Rc<Self>`) are all `'static`.
    fn spawn<T: 'static>(
        self: Rc<Self>,
        registry: &CoreTaskRegistry<B>,
        tq: Rc<RefCell<TaskQueue<B>>>,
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
        registry: &CoreTaskRegistry<B>,
        tq: Rc<RefCell<TaskQueue<B>>>,
        future: impl Future<Output = T>,
    ) -> (Runnable, JoinHandle<T>) {
        assert!(
            core::ptr::eq(self.owner.as_ptr(), registry),
            "scheduler registry does not match owning executor"
        );
        let (latency_matters, task_queue_index) = {
            let tq = tq.borrow();
            let latency_matters = match tq.latency {
                Latency::Matters(_) => true,
                Latency::NotImportant => false,
            };
            (latency_matters, tq.index())
        };
        let owner_id = self.owner_id;
        let guard = LiveTaskGuard::new(self);
        let schedule = move |runnable: Runnable| guard.0.schedule(runnable);

        spawn_local_with_hooks_unchecked::<_, T, _, B::TaskHooks, _>(
            owner_id,
            task_queue_index,
            registry.as_core(),
            future,
            schedule,
            latency_matters,
        )
    }

    /// Spawns a task without running or scheduling it, handing back its
    /// runnable, for tests that drive the scheduler's queues by hand.
    pub fn spawn_unscheduled<T: 'static>(
        self: Rc<Self>,
        registry: &CoreTaskRegistry<B>,
        tq: Rc<RefCell<TaskQueue<B>>>,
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
        registry: &CoreTaskRegistry<B>,
        tq: Rc<RefCell<TaskQueue<B>>>,
        future: impl Future<Output = T>,
    ) -> (Task<T>, usize) {
        let (runnable, handle) = self.spawn_unchecked(registry, tq, future);
        let address = runnable.address();
        {
            let _scope = B::TaskHooks::enter_scope(runnable.raw_ptr(), "run");
            runnable.run();
        }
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
        registry: &CoreTaskRegistry<B>,
        tq: Rc<RefCell<TaskQueue<B>>>,
        future: impl Future<Output = T>,
    ) -> Task<T> {
        let (runnable, handle) = self.spawn_unchecked(registry, tq, future);
        runnable.schedule();
        Task(Some(handle))
    }
}
