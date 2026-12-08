//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Executor resources retained while a task destructor can release its owner.

use alloc::{
    boxed::Box,
    collections::btree_map::Entry,
    rc::{Rc, Weak},
    string::String,
};
use core::{cell::RefCell, fmt, future::Future, mem, ops::Deref, pin::Pin};

use scopeguard::defer;

use crate::{
    error::QueueErrorKind,
    executor::{
        multitask,
        queue::{ExecutorQueues, TaskQueue},
        ExecutorBackend, ExecutorStats, Latency, LocalContextSlot, TaskQueueHandle, TaskQueueStats,
        WeakExecutorBackend,
    },
    task::TaskRegistry,
    Shares,
};

/// Pinned task registry holding a weak reference back to its owning executor's
/// context so tasks destroyed outside the executor can recover cleanup context.
pub struct CoreTaskRegistry<B: ExecutorBackend> {
    inner: Pin<Box<TaskRegistry<WeakCoreContext<B>>>>,
}

impl<B: ExecutorBackend> fmt::Debug for CoreTaskRegistry<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreTaskRegistry")
            .field("shutting_down", &self.inner.is_shutting_down())
            .field("cleanup_active", &self.inner.cleanup_active.get())
            .finish_non_exhaustive()
    }
}

impl<B: ExecutorBackend> CoreTaskRegistry<B> {
    /// Creates a new pinned task registry carrying `context`.
    pub fn new(context: WeakCoreContext<B>) -> Self {
        Self {
            inner: Box::pin(TaskRegistry::new(context)),
        }
    }

    /// Returns a pinned reference to the underlying [`TaskRegistry`].
    #[inline]
    pub fn as_core(&self) -> Pin<&TaskRegistry<WeakCoreContext<B>>> {
        self.inner.as_ref()
    }

    /// Upgrades the stored weak context into a live [`CoreContext`] when the
    /// owning executor's queues and backend are still alive.
    pub fn context(self: &Rc<Self>) -> Option<CoreContext<B>> {
        self.inner.context().upgrade(self)
    }
}

impl<B: ExecutorBackend> Deref for CoreTaskRegistry<B> {
    type Target = TaskRegistry<WeakCoreContext<B>>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

struct Reset<B: ExecutorBackend> {
    previous: *const CoreContext<B>,
}

impl<B: ExecutorBackend> Drop for Reset<B> {
    /// # Safety
    /// Internal invariant: restores the exact pointer previously saved by
    /// [`CoreContext::enter`] on the same thread/core.
    #[inline(always)]
    fn drop(&mut self) {
        unsafe {
            B::Slot::swap_current_ptr(self.previous);
        }
    }
}

/// Shared resources used by the executor and retained independently during cleanup.
pub struct CoreContext<B: ExecutorBackend> {
    pub(crate) queues: Rc<RefCell<ExecutorQueues<B>>>,
    pub(crate) tasks: Rc<CoreTaskRegistry<B>>,
    pub(crate) id: usize,
    pub(crate) backend: B,
}

impl<B: ExecutorBackend> fmt::Debug for CoreContext<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreContext")
            .field("id", &self.id)
            .field("queues", &self.queues)
            .field("tasks", &self.tasks)
            .finish_non_exhaustive()
    }
}

impl<B: ExecutorBackend> CoreContext<B> {
    /// Returns this executor's numeric identifier.
    #[inline(always)]
    pub fn id(&self) -> usize {
        self.id
    }

    /// Returns a reference to the platform backend.
    #[inline(always)]
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Returns the shared scheduler queue state (for backend and white-box tests).
    #[inline(always)]
    pub(crate) fn queues(&self) -> &Rc<RefCell<ExecutorQueues<B>>> {
        &self.queues
    }

    /// Returns this executor's pinned task registry.
    #[inline(always)]
    pub(crate) fn tasks(&self) -> &Rc<CoreTaskRegistry<B>> {
        &self.tasks
    }

    /// Returns whether the backend signals that the current slice should yield.
    #[inline(always)]
    pub fn need_preempt(&self) -> bool {
        self.backend.need_preempt()
    }

    /// Returns whether a task queue slice is known to be running right now,
    /// returning `false` if the queue cell is currently borrowed.
    #[inline(always)]
    pub fn in_slice_try(&self) -> bool {
        self.queues.try_borrow().is_ok_and(|queues| queues.in_slice)
    }

    /// Installs `self` into `B::Slot` for the duration of `f`, restoring the
    /// previous context on both normal return and unwinding.
    ///
    /// # Safety
    /// Internal invariant: `self` remains borrowed and immovable on the caller's
    /// stack frame until `_reset` restores the previous slot pointer.
    #[inline(always)]
    pub(crate) fn enter<T>(&self, f: impl FnOnce() -> T) -> T {
        let previous = unsafe { B::Slot::swap_current_ptr(self as *const Self) };
        let _reset = Reset::<B> { previous };
        f()
    }

    /// Calls `f` with the installed context, if any, using a single slot read.
    ///
    /// # Safety
    /// Internal invariant: any non-null pointer in `B::Slot` was installed by
    /// `Self::enter`, whose `&Self` borrow outlives the entire execution of
    /// `f`, and `f`'s argument lifetime cannot escape through `T`.
    #[inline(always)]
    pub fn with_optional<T>(f: impl FnOnce(Option<&Self>) -> T) -> T {
        unsafe { f(B::Slot::current_ptr().as_ref()) }
    }

    /// Calls `f` if an executor context is currently installed on this core.
    #[inline(always)]
    pub fn try_with_current<T>(f: impl FnOnce(&Self) -> T) -> Option<T> {
        Self::with_optional(|ctx| ctx.map(f))
    }

    /// Calls `f` with the installed executor context, panicking if none is active.
    #[inline(always)]
    pub fn with_current<T>(f: impl FnOnce(&Self) -> T) -> T {
        Self::try_with_current(f).expect("cannot access the executor outside LocalExecutor::run")
    }

    /// Returns the ID of the executor currently active on this core, if any.
    #[inline(always)]
    pub fn current_id() -> Option<usize> {
        Self::try_with_current(Self::id)
    }

    /// Returns whether an executor context is currently installed in `B::Slot`.
    #[inline(always)]
    pub fn is_slot_set() -> bool {
        !B::Slot::current_ptr().is_null()
    }

    /// The default queue, which initialization creates and `remove_task_queue`
    /// refuses to remove, so it is there for the executor's whole life.
    fn cleanup_queue(&self) -> Rc<RefCell<TaskQueue<B>>> {
        self.queues
            .borrow()
            .available_executors
            .get(&TaskQueueHandle::default().index())
            .cloned()
            .expect("the default task queue is never removed")
    }

    /// Provides queue and backend context without retaining the public executor.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub(crate) fn with_cleanup<T>(
        &self,
        queue: Option<Rc<RefCell<TaskQueue<B>>>>,
        f: impl FnOnce() -> T,
    ) -> T {
        let was_active = self.tasks.cleanup_active.replace(true);
        defer!(self.tasks.cleanup_active.set(was_active));
        self.enter(|| {
            let queue = queue
                .or_else(|| self.queues.borrow().active_executing.clone())
                .unwrap_or_else(|| self.cleanup_queue());
            let (handle, latency) = {
                let state = queue.borrow();
                (state.stats.index, state.latency)
            };
            let (previous, owner) = {
                let mut queues = self.queues.borrow_mut();
                let previous = queues.active_executing.replace(queue);
                let owner = queues.slice_owner;
                if queues.in_slice && owner.is_none() {
                    queues.slice_owner = Some(
                        previous
                            .as_ref()
                            .and_then(|queue| queue.try_borrow().ok())
                            .map_or(usize::MAX, |queue| queue.index()),
                    );
                }
                (previous, owner)
            };
            let mut restore = scopeguard::guard(None::<B::QueueContext>, |previous_queue_ctx| {
                if !was_active && self.tasks.is_shutting_down() {
                    self.finish_shutdown();
                }
                let current = {
                    let mut queues = self.queues.borrow_mut();
                    queues.slice_owner = owner;
                    mem::replace(&mut queues.active_executing, previous)
                };
                if let Some(previous_queue_ctx) = previous_queue_ctx {
                    self.backend.restore_queue(previous_queue_ctx);
                }
                drop(current);
            });
            *restore = Some(self.backend.enter_queue(handle, latency));
            f()
        })
    }

    /// Drains shutdown work once the outermost cleanup callback has returned.
    /// Take one runnable at a time so destructors run without queue borrows and
    /// any tasks or queues they create are included in the next iteration.
    fn finish_shutdown(&self) {
        loop {
            if self.tasks.shutdown_next() {
                continue;
            }
            let task = self
                .queues
                .borrow()
                .available_executors
                .values()
                .find_map(|queue| queue.borrow_mut().get_task());
            let Some(task) = task else { break };
            drop(task);
        }
    }

    /// A removed queue must defer destruction until reactor borrows are released.
    ///
    /// The cancelled runnable goes to the default queue directly, never to a
    /// window: a window keeps runnable the queue of the runnable it holds,
    /// which is the removed queue here, so a held cleanup would leave the
    /// default queue idle with the cleanup still to run. No borrow is held
    /// while it is cancelled, since cancelling wakes a task awaiting it, whose
    /// schedule borrows the queues.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub(crate) fn schedule_cleanup(&self, runnable: multitask::Runnable) {
        self.forget_preempted(&runnable);
        runnable.cancel();
        let queue = self.cleanup_queue();
        queue.borrow_mut().runnables.push_back(runnable);
        self.queues.borrow_mut().maybe_activate(queue);
    }

    /// Activates the owning executor's queue even while another executor runs.
    ///
    /// The task that was running when the last slice was preempted is held
    /// rather than queued, until the window that slice opened ends.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    #[inline]
    pub(crate) fn schedule(&self, queue: Rc<RefCell<TaskQueue<B>>>, runnable: multitask::Runnable) {
        let mut queues = self.queues.borrow_mut();
        let runnable = if queues.preempted.is_some() {
            match queues.hold(&queue, runnable) {
                Ok(displaced) => {
                    drop(queues);
                    if let Some(displaced) = displaced {
                        self.requeue(displaced);
                    }
                    return;
                }
                Err(runnable) => runnable,
            }
        } else {
            runnable
        };
        queue.borrow_mut().runnables.push_back(runnable);
        queues.maybe_activate(queue);
    }

    /// Forgets `runnable`'s task in the open window, if one remembers it and
    /// holds nothing of it, before the task is destroyed without being held:
    /// cancelled for cleanup, or dropped in cleanup for another executor. A
    /// task allocated at its address later is then not taken for it.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub(crate) fn forget_preempted(&self, runnable: &multitask::Runnable) {
        if let Some(preempted) = self.queues.borrow_mut().preempted.as_mut() {
            preempted.forget(runnable.address());
        }
    }

    /// Queues a runnable a window held or displaced at the back of its queue,
    /// as a wake would, without holding it again. One whose queue is gone goes
    /// to cleanup.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub(crate) fn requeue(&self, runnable: multitask::Runnable) {
        let Some(queue) = self.get_queue(&TaskQueueHandle::from_index(runnable.task_queue_index()))
        else {
            self.schedule_cleanup(runnable);
            return;
        };
        queue.borrow_mut().runnables.push_back(runnable);
        self.queues.borrow_mut().maybe_activate(queue);
    }

    /// Ends the window a preempted slice opened: forgets which tasks were
    /// running and queues those it held behind the tasks woken in the
    /// window, the inline tasks first, in the order they were queued.
    ///
    /// Called when the next round starts, before the executor parks, and when
    /// `run` returns, so a held runnable is never left behind for a park,
    /// another `run`, or shutdown. Each is queued the way a wake would queue
    /// it, so a queue that is gone sends it to cleanup.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub(crate) fn end_preempted_window(&self) {
        let Some(preempted) = self.queues.borrow_mut().close_window() else {
            return;
        };
        for held in preempted.inline.into_iter().chain(preempted.last) {
            if let Some(runnable) = held.runnable {
                self.requeue(runnable);
            }
        }
    }

    /// Creates a new task queue with the specified scheduling parameters.
    pub fn create_task_queue<S>(&self, shares: Shares, latency: Latency, name: S) -> TaskQueueHandle
    where
        S: Into<String>,
    {
        let index = {
            let mut ex = self.queues.borrow_mut();
            let index = ex.executor_index;
            ex.executor_index += 1;
            index
        };

        let handle = TaskQueueHandle::from_index(index);
        let tq = TaskQueue::new(
            handle,
            name,
            shares,
            latency,
            self.id,
            &self.tasks,
            self.backend.clock(),
        );

        let latency_queues_exist = {
            let mut queues = self.queues.borrow_mut();
            queues.available_executors.insert(index, tq);
            queues.add_latency(latency);
            queues.latency_queues_exist()
        };
        self.backend.inform_latency_queues(latency_queues_exist);
        if let Latency::Matters(latency) = latency {
            self.backend.tighten_preempt_timer(latency);
        }
        handle
    }

    /// Removes an idle non-default task queue with no live tasks.
    ///
    /// Returns [`QueueErrorKind::StillActive`] if `handle` is the default
    /// queue, is currently executing, has runnable tasks, or still owns any
    /// live task (including tasks parked on timers, I/O, or synchronization
    /// primitives, or pending cancellation cleanup).
    ///
    /// The removed queue is dropped after the queues are released: a dynamic
    /// shares manager it owns may run destructors that reach the executor.
    ///
    /// The default queue is refused: `spawn` and `run` place work in it, and a
    /// task woken in a missing queue is cancelled.
    pub fn remove_task_queue(&self, handle: TaskQueueHandle) -> Result<(), QueueErrorKind> {
        if handle == TaskQueueHandle::default() {
            return Err(QueueErrorKind::StillActive);
        }
        let (removed, latency_queues_exist) = {
            let mut queues = self.queues.borrow_mut();
            if queues
                .active_executing
                .as_ref()
                .is_some_and(|queue| queue.borrow().stats.index == handle)
            {
                return Err(QueueErrorKind::StillActive);
            }

            let queue_entry = queues.available_executors.entry(handle.index());
            let Entry::Occupied(entry) = queue_entry else {
                return Err(QueueErrorKind::NotFound);
            };
            {
                let queue = entry.get().borrow();
                if queue.is_active() || queue.has_live_tasks() {
                    return Err(QueueErrorKind::StillActive);
                }
            }
            let removed = entry.remove();
            queues.remove_latency(removed.borrow().latency);
            let latency_queues_exist = queues.latency_queues_exist();
            (removed, latency_queues_exist)
        };
        self.backend.inform_latency_queues(latency_queues_exist);
        drop(removed);
        Ok(())
    }

    /// Looks up a registered task queue by handle.
    pub(crate) fn get_queue(&self, handle: &TaskQueueHandle) -> Option<Rc<RefCell<TaskQueue<B>>>> {
        self.queues
            .borrow()
            .available_executors
            .get(&handle.index())
            .cloned()
    }

    /// Returns the handle of the currently executing task queue.
    pub fn current_task_queue(&self) -> TaskQueueHandle {
        self.queues
            .borrow()
            .active_executing
            .as_ref()
            .unwrap()
            .borrow()
            .stats
            .index
    }

    /// Marks the currently executing task queue to yield after this task returns.
    pub fn mark_me_for_yield(&self) {
        let queues = self.queues.borrow();
        let mut me = queues.active_executing.as_ref().unwrap().borrow_mut();
        me.yielded = true;
    }

    /// Reads and resets scheduling stats for a single task queue.
    pub fn task_queue_stats(
        &self,
        handle: TaskQueueHandle,
    ) -> Result<TaskQueueStats, QueueErrorKind> {
        match self.get_queue(&handle) {
            Some(queue) => Ok(queue.borrow_mut().stats.take()),
            None => Err(QueueErrorKind::NotFound),
        }
    }

    /// Reads and resets scheduling stats for every task queue, extending `output`.
    pub fn all_task_queue_stats<V>(&self, mut output: V) -> V
    where
        V: Extend<TaskQueueStats>,
    {
        output.extend(
            self.queues
                .borrow()
                .available_executors
                .values()
                .map(|queue| queue.borrow_mut().stats.take()),
        );
        output
    }

    /// Reads and resets executor-wide scheduling stats.
    pub fn executor_stats(&self) -> ExecutorStats {
        mem::take(&mut self.queues.borrow_mut().stats)
    }

    /// Spawns a `'static` task into the running queue and polls it at once,
    /// inside the poll of the task spawning it.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    ///
    /// # Safety
    /// Internal invariant: `future` and `T` are `'static`, satisfying
    /// [`Self::spawn_internal_unchecked`].
    pub fn spawn_internal<T: 'static>(
        &self,
        future: impl Future<Output = T> + 'static,
    ) -> multitask::Task<T> {
        unsafe { self.spawn_internal_unchecked(future) }
    }

    /// Spawns a task without `'static` bounds into the running queue and polls
    /// it at once, inside the poll of the task spawning it.
    ///
    /// If the preempt timer fired during that poll, the spawned task, not its
    /// spawner, spent the slice, and the window a preempted slice opens is
    /// opened for it there and then, unless the poll finished it: a finished
    /// task can be neither queued nor woken, and once its handle is gone its
    /// address can go to a task spawned later in the slice. It was queued as its poll returned if it
    /// woke itself, so it is at the back of its queue and is held from there,
    /// before anything its spawner queues after it. The timer is sampled
    /// before the poll as well, so that a task spawned after it fired is not
    /// taken for the one that spent the slice.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    ///
    /// # Safety
    /// The caller must guarantee that `future` and any stored output `T` are
    /// dropped before any non-`'static` references they capture become invalid.
    pub unsafe fn spawn_internal_unchecked<T>(
        &self,
        future: impl Future<Output = T>,
    ) -> multitask::Task<T> {
        let tq = self
            .queues
            .borrow()
            .active_executing
            .clone()
            .or_else(|| self.get_queue(&TaskQueueHandle::default()))
            .unwrap();

        let scheduler = tq.borrow().scheduler.clone();
        let was_preempting = self.need_preempt();
        let (task, address) = scheduler.spawn_and_run_unchecked(&self.tasks, tq, future);
        if !was_preempting && self.need_preempt() && !task.is_finished() {
            self.queues.borrow_mut().preempted_inline(address);
        }
        task
    }

    /// Spawns a `'static` task into the specified queue without polling it
    /// inline.
    ///
    /// # Safety
    /// Internal invariant: `F` and `T` are `'static`, satisfying
    /// [`Self::spawn_into_unchecked`].
    pub fn spawn_into<T: 'static, F>(
        &self,
        future: F,
        handle: TaskQueueHandle,
    ) -> Result<multitask::Task<T>, QueueErrorKind>
    where
        F: Future<Output = T> + 'static,
    {
        unsafe { self.spawn_into_unchecked(future, handle) }
    }

    /// Spawns a task without `'static` bounds into the specified queue without
    /// polling it inline.
    ///
    /// # Safety
    /// The caller must guarantee that `future` and any stored output `T` are
    /// dropped before any non-`'static` references they capture become invalid.
    pub unsafe fn spawn_into_unchecked<T, F>(
        &self,
        future: F,
        handle: TaskQueueHandle,
    ) -> Result<multitask::Task<T>, QueueErrorKind>
    where
        F: Future<Output = T>,
    {
        let tq = self.get_queue(&handle).ok_or(QueueErrorKind::NotFound)?;
        let scheduler = tq.borrow().scheduler.clone();

        Ok(scheduler.spawn_and_schedule_unchecked(&self.tasks, tq, future))
    }
}

/// Tasks can recover an idle owner's context without keeping its resources alive.
pub struct WeakCoreContext<B: ExecutorBackend> {
    queues: Weak<RefCell<ExecutorQueues<B>>>,
    id: usize,
    backend: B::Weak,
}

impl<B: ExecutorBackend> fmt::Debug for WeakCoreContext<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeakCoreContext")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl<B: ExecutorBackend> Default for WeakCoreContext<B>
where
    B::Weak: Default,
{
    fn default() -> Self {
        Self {
            queues: Weak::new(),
            id: 0,
            backend: B::Weak::default(),
        }
    }
}

impl<B: ExecutorBackend> WeakCoreContext<B> {
    /// Creates a weak handle to the executor's queues and backend.
    pub(crate) fn new(id: usize, queues: &Rc<RefCell<ExecutorQueues<B>>>, backend: &B) -> Self {
        Self {
            queues: Rc::downgrade(queues),
            id,
            backend: backend.downgrade(),
        }
    }

    /// Upgrades the weak handle into a temporary [`CoreContext`] for task
    /// cleanup when the owning executor is still alive.
    pub(crate) fn upgrade(&self, tasks: &Rc<CoreTaskRegistry<B>>) -> Option<CoreContext<B>> {
        Some(CoreContext {
            queues: self.queues.upgrade()?,
            tasks: tasks.clone(),
            id: self.id,
            backend: self.backend.upgrade()?,
        })
    }
}
