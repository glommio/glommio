//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! OS-agnostic `#![no_std]` + `alloc` cooperative thread-per-core executor
//! engine parameterized over monomorphized platform traits.

#![warn(missing_docs, missing_debug_implementations)]

use alloc::{rc::Rc, string::String};
use core::{
    cell::RefCell,
    fmt,
    future::Future,
    mem,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
    time::Duration,
};

use crate::{
    error::QueueErrorKind,
    task::TaskHooks,
    time::{Clock, MonotonicInstant},
    Shares,
};

mod context;
mod multitask;
mod queue;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod window_model;

pub use crate::executor::{
    context::{CoreContext, CoreTaskRegistry, WeakCoreContext},
    multitask::Task,
};

use crate::executor::queue::{ExecutorQueues, TaskQueue};

/// Private items exposed via `glommio_core::__private::executor` for sibling
/// workspace crates and white-box tests.
pub(crate) mod internal {
    pub use super::{
        multitask::{Runnable, Scheduler},
        queue::{ExecutorQueues, Held, Preempted, TaskQueue},
    };
    use super::{CoreContext, CoreExecutor, CoreTaskRegistry, ExecutorBackend, TaskQueueHandle};
    use alloc::rc::Rc;
    use core::{cell::RefCell, time::Duration};

    /// Constructs a [`TaskQueueHandle`] from a raw queue index.
    #[inline]
    pub const fn task_queue_handle(index: usize) -> TaskQueueHandle {
        TaskQueueHandle { index }
    }

    /// Returns the shared scheduler queue state for white-box tests.
    #[inline]
    pub fn context_queues<B: ExecutorBackend>(
        context: &CoreContext<B>,
    ) -> &Rc<RefCell<ExecutorQueues<B>>> {
        context.queues()
    }

    /// Installs `context` in `B::Slot` for the duration of `f` in white-box tests.
    #[inline]
    pub fn context_enter<B: ExecutorBackend, T>(
        context: &CoreContext<B>,
        f: impl FnOnce() -> T,
    ) -> T {
        context.enter(f)
    }

    /// Returns the pinned task registry owned by `context`.
    #[inline]
    pub fn context_tasks<B: ExecutorBackend>(context: &CoreContext<B>) -> &Rc<CoreTaskRegistry<B>> {
        context.tasks()
    }

    /// Looks up a registered task queue by handle for white-box tests.
    #[inline]
    pub fn context_get_queue<B: ExecutorBackend>(
        context: &CoreContext<B>,
        handle: &TaskQueueHandle,
    ) -> Option<Rc<RefCell<TaskQueue<B>>>> {
        context.get_queue(handle)
    }

    /// Runs `f` in `context`'s cleanup scope: the running queue, or the
    /// default one outside a slice, as destructors that can reach the executor
    /// expect.
    #[inline]
    pub fn context_with_cleanup<B: ExecutorBackend, T>(
        context: &CoreContext<B>,
        f: impl FnOnce() -> T,
    ) -> T {
        context.with_cleanup(None, f)
    }

    /// Closes any open preempted window and requeues held runnables.
    #[inline]
    pub fn context_end_preempted_window<B: ExecutorBackend>(context: &CoreContext<B>) {
        context.end_preempted_window();
    }

    /// Requeues a held or displaced runnable onto its queue (or cleanup if gone).
    #[inline]
    pub fn context_requeue<B: ExecutorBackend>(context: &CoreContext<B>, runnable: Runnable) {
        context.requeue(runnable);
    }

    /// Records the last task polled in a preempted slice for white-box tests.
    #[inline]
    pub fn queues_preempted_last<B: ExecutorBackend>(
        queues: &mut ExecutorQueues<B>,
        queue: &Rc<RefCell<TaskQueue<B>>>,
        task: Option<usize>,
        vruntime: u64,
    ) -> Option<Runnable> {
        queues.preempted_last(queue, task, vruntime)
    }

    /// Invokes `run_task_queues` directly for white-box tests, returning
    /// whether the pass ended idle.
    #[inline]
    pub fn executor_run_task_queues_idle<B: ExecutorBackend>(executor: &CoreExecutor<B>) -> bool {
        executor.run_task_queues() == super::TaskQueueRun::Idle
    }

    /// Returns the executor's current preempt timer duration for white-box tests.
    #[inline]
    pub fn executor_preempt_timer_duration<B: ExecutorBackend>(
        executor: &CoreExecutor<B>,
    ) -> Duration {
        executor.preempt_timer_duration()
    }

    /// Invokes `finish_task_queue_run` directly for white-box scheduler tests.
    #[inline]
    pub fn executor_finish_task_queue_run<B: ExecutorBackend>(
        executor: &CoreExecutor<B>,
        queue: Rc<RefCell<TaskQueue<B>>>,
        runtime: Duration,
        tasks_executed_this_loop: u64,
        preempted: Option<(Option<usize>, u64)>,
        unwinding: bool,
    ) {
        executor.finish_task_queue_run(
            queue,
            runtime,
            tasks_executed_this_loop,
            preempted,
            unwinding,
        );
    }
}

/// Represents the latency requirements of a task queue.
///
/// Latency requirements are hints to the scheduler that a task queue is latency
/// sensitive. Latency sensitive tasks will be placed in their own I/O ring,
/// and tasks in background classes can cooperatively preempt themselves in
/// the faces of pending events for latency classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Latency {
    /// Tasks marked as `Latency::Matters` will cooperatively signal to other
    /// tasks that they should preempt often. The `Duration` argument
    /// contributes to the rate of preemption of the scheduler.
    ///
    /// For as long as such a queue exists, runnable or idle, the executor's
    /// preempt timer is no longer than the `Duration`, so that an event for
    /// the queue, such as a timer coming due, is noticed within it while
    /// another queue holds the CPU. A `Duration` longer than the executor's
    /// configured preempt timer leaves that timer as it is. A queue created
    /// while another queue's slice runs shortens the timer from the reactor's
    /// next pass, which re-arms it.
    ///
    /// A timer registered while a task in such a queue runs, a sleep or an
    /// I/O timeout, makes `need_preempt` true when it comes due, so that a
    /// queue holding the CPU and yielding on it gives way then rather than at
    /// the next preemption, however much sooner that is. A timer keeps what it
    /// was registered as: one first awaited in another queue's slice does not
    /// do this when a task here awaits it later, and one registered outside
    /// any slice does whenever such a queue exists.
    Matters(Duration),

    /// Tasks marked as `Latency::NotImportant` will not signal to other tasks
    /// that they should preempt often.
    NotImportant,
}

/// An opaque handle indicating in which queue a group of tasks will execute.
/// Tasks in the same group will execute in FIFO order but no guarantee is made
/// about ordering on different task queues.
#[derive(Default, Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub struct TaskQueueHandle {
    index: usize,
}

impl TaskQueueHandle {
    /// Constructs a handle for an internal queue index.
    #[inline]
    pub(crate) const fn from_index(index: usize) -> Self {
        Self { index }
    }

    /// Returns a numeric ID that uniquely identifies this Task queue
    pub fn index(&self) -> usize {
        self.index
    }
}

/// Allows information about the current state of this executor to be consumed
/// by applications.
///
/// The counters cover the interval since the stats were last read: reading
/// them returns them and resets them to zero. Two readers each see only part
/// of the total, so keep a single reader and sum its readings for a running
/// total.
#[derive(Debug, Copy, Clone, Default)]
pub struct ExecutorStats {
    pub(crate) executor_runtime: Duration,
    /// `total_runtime` includes poll io time, excludes spin loop time.
    pub(crate) total_runtime: Duration,
    pub(crate) scheduler_runs: u64,
    pub(crate) tasks_executed: u64,
}

impl ExecutorStats {
    pub(crate) fn new() -> Self {
        Self {
            executor_runtime: Duration::from_nanos(0),
            total_runtime: Duration::from_nanos(0),
            scheduler_runs: 0,
            tasks_executed: 0,
        }
    }

    /// The total amount of runtime in this executor since the stats were last
    /// read.
    ///
    /// This is especially important for spinning executors, since the amount of
    /// CPU time you will see in the operating system will be a far cry from
    /// the CPU time it actually spent executing. Sleeping or Spinning are
    /// not accounted here
    pub fn executor_runtime(&self) -> Duration {
        self.executor_runtime
    }

    /// The total amount of runtime in this executor, plus poll io time
    pub fn total_runtime(&self) -> Duration {
        self.total_runtime
    }

    /// Returns the amount of times the scheduler loop was called. Glommio
    /// scheduler selects a task queue to run and runs many tasks in that
    /// task queue. This number corresponds to the amount of times was
    /// called upon to select a new queue.
    pub fn scheduler_runs(&self) -> u64 {
        self.scheduler_runs
    }

    /// Returns the amount of tasks executed in the system, over all queues.
    pub fn tasks_executed(&self) -> u64 {
        self.tasks_executed
    }
}

/// Allows information about the current state of a particular task queue to be
/// consumed by applications.
///
/// [`runtime`] and [`queue_selected`] cover the interval since this queue's
/// stats were last read: reading resets them to zero. Two readers each see
/// only part of the total, so keep a single reader and sum its readings for a
/// running total. [`index`] and [`current_shares`] are not reset.
///
/// [`runtime`]: TaskQueueStats::runtime
/// [`queue_selected`]: TaskQueueStats::queue_selected
/// [`index`]: TaskQueueStats::index
/// [`current_shares`]: TaskQueueStats::current_shares
#[derive(Debug, Copy, Clone)]
pub struct TaskQueueStats {
    pub(crate) index: TaskQueueHandle,
    /// So we can easily produce a handle.
    pub(crate) reciprocal_shares: u64,
    pub(crate) queue_selected: u64,
    pub(crate) runtime: Duration,
}

impl TaskQueueStats {
    pub(crate) fn new(index: TaskQueueHandle, reciprocal_shares: u64) -> Self {
        Self {
            index,
            reciprocal_shares,
            runtime: Duration::from_nanos(0),
            queue_selected: 0,
        }
    }

    /// Returns a numeric ID that uniquely identifies this Task queue
    pub fn index(&self) -> TaskQueueHandle {
        self.index
    }

    /// Returns the current number of shares in this task queue.
    ///
    /// If the task queue is configured to use static shares this will never
    /// change. If the task queue is configured to use dynamic shares, this
    /// returns a sample of the shares values the last time the scheduler
    /// ran.
    pub fn current_shares(&self) -> usize {
        ((1u64 << 22) / self.reciprocal_shares) as usize
    }

    /// Returns the runtime this task queue has received since its stats were
    /// last read
    pub fn runtime(&self) -> Duration {
        self.runtime
    }

    /// Returns the number of times this queue was selected to be executed since
    /// its stats were last read. In conjunction with the runtime, you can
    /// extract an average of the amount of time this queue tends to run for
    pub fn queue_selected(&self) -> u64 {
        self.queue_selected
    }

    pub(crate) fn take(&mut self) -> Self {
        mem::replace(
            self,
            Self {
                index: self.index,
                reciprocal_shares: self.reciprocal_shares,
                queue_selected: Default::default(),
                runtime: Default::default(),
            },
        )
    }
}

/// Platform-owned per-core context pointer slot (monomorphized per backend;
/// zero dynamic dispatch).
///
/// On Linux/std targets this is backed by `thread_local!` or nightly
/// `#[thread_local]`; on bare-metal targets it can use per-core registers
/// (`GS` base, `TPIDR_EL1`) or a core-ID-indexed array.
///
/// # Safety
///
/// Implementors must uphold all of the following invariants:
///
/// 1. Storage must be strictly thread-local or core-local: reads and writes on
///    one thread/core must never race with or observe pointers installed on
///    another thread/core.
/// 2. Storage must be dedicated exclusively to `B`: it must never be shared
///    with another [`ExecutorBackend`] type or modified by anything other than
///    `<Self as LocalContextSlot<B>>::swap_current_ptr`.
/// 3. Initially (before any [`Self::swap_current_ptr`] call on the current
///    thread/core), [`Self::current_ptr`] must return `core::ptr::null()`, and
///    afterward it must return the exact `next` pointer stored by the
///    immediately preceding [`Self::swap_current_ptr`] call on this
///    thread/core.
/// 4. [`Self::swap_current_ptr`] must atomically (with respect to interrupts
///    that could observe this slot on the same core) store `next` and return
///    the exact pointer stored by the immediately preceding swap on this
///    thread/core.
/// 5. Neither method may reenter executor or task operations.
pub unsafe trait LocalContextSlot<B: ExecutorBackend>: Sized {
    /// Returns the currently installed [`CoreContext`] pointer for this core,
    /// or `core::ptr::null()` if no executor is active.
    fn current_ptr() -> *const CoreContext<B>;

    /// Installs `next` as the current context pointer and returns the previous
    /// pointer.
    ///
    /// # Safety
    /// If `next` is non-null, the caller must guarantee that the pointee
    /// remains valid and immovable until a matching swap restores the prior
    /// pointer before the pointee is moved or dropped.
    unsafe fn swap_current_ptr(next: *const CoreContext<B>) -> *const CoreContext<B>;
}

/// Weak handle to an [`ExecutorBackend`] stored inside [`CoreTaskRegistry`]
/// so tasks cleaned up outside the executor can temporarily recover backend
/// context without retaining the executor alive.
pub trait WeakExecutorBackend<B: ExecutorBackend>: Sized {
    /// Upgrades the weak backend handle into a live backend instance, or
    /// returns `None` if the owning executor has already torn down its backend
    /// resources.
    fn upgrade(&self) -> Option<B>;
}

/// Monomorphized platform backend driving [`CoreExecutor`].
pub trait ExecutorBackend: Sized + 'static {
    /// Monotonic clock used for queue accounting, dynamic share adjustment, and
    /// spin-before-park timeouts.
    type Clock: Clock;
    /// Per-core context slot storing `*const CoreContext<Self>`.
    type Slot: LocalContextSlot<Self>;
    /// Task lifecycle and cross-core wake hooks erased into each task's vtable.
    type TaskHooks: TaskHooks;
    /// Weak backend handle stored in [`CoreTaskRegistry`] for out-of-run
    /// cleanup.
    type Weak: WeakExecutorBackend<Self>;
    /// Error type returned by [`Self::react`] and [`Self::spin_poll`].
    type Error: fmt::Debug;
    /// Saved queue-context state returned by [`Self::enter_queue`] and passed
    /// back to [`Self::restore_queue`].
    type QueueContext;
    /// Optional guard held across a task queue's execution slice (for example,
    /// Linux's `StallDetectorGuard`).
    type SliceGuard;

    /// Returns a reference to this backend's monotonic clock.
    fn clock(&self) -> &Self::Clock;

    /// Creates a weak handle to this backend for task-registry cleanup.
    fn downgrade(&self) -> Self::Weak;

    /// Returns whether the current task queue slice should yield.
    fn need_preempt(&self) -> bool;

    /// Invoked at the start of every iteration of the task-queue service loop.
    #[inline(always)]
    fn prepare_round_iteration(&self) {}

    /// Drives the reactor/event loop once, optionally parking when `may_sleep`
    /// is `true`.
    ///
    /// Contract (required by `window_model`): due timer wakers must run
    /// **before** ring/event draining clears `need_preempt`, and `need_preempt`
    /// must never be cleared mid-slice.
    fn react(
        &self,
        timeout: impl Fn() -> Option<Duration>,
        may_sleep: bool,
    ) -> Result<bool, Self::Error>;

    /// Performs a non-blocking spin poll while idle before parking.
    ///
    /// Returns `Ok(true)` if work arrived and parking should be skipped.
    fn spin_poll(&self) -> Result<bool, Self::Error> {
        Ok(false)
    }

    /// Notifies the backend whether any `Latency::Matters` task queue exists.
    fn inform_latency_queues(&self, _exist: bool) {}

    /// Shortens an already-armed preempt timer to at most `latency` when a new
    /// latency-sensitive queue is created mid-slice.
    fn tighten_preempt_timer(&self, _latency: Duration) {}

    /// Installs `handle`/`latency` as the active queue context, returning the
    /// prior context so cleanup scopes can restore it via [`Self::restore_queue`].
    fn enter_queue(&self, handle: TaskQueueHandle, latency: Latency) -> Self::QueueContext;

    /// Restores a queue context previously returned by [`Self::enter_queue`].
    fn restore_queue(&self, prev: Self::QueueContext);

    /// Returns whether [`Self::enter_slice`] should be called for the upcoming
    /// slice (allowing zero-allocation bypass when stall detection is disabled).
    #[inline(always)]
    fn wants_slice_guard(&self) -> bool {
        false
    }

    /// Invoked after `enter_queue` and dynamic share adjustment to arm optional
    /// per-slice monitoring (such as stall detection).
    fn enter_slice(
        &self,
        _handle: TaskQueueHandle,
        _name: String,
        _start: <Self::Clock as Clock>::Instant,
        _preempt_duration: Duration,
    ) -> Option<Self::SliceGuard> {
        None
    }

    /// Returns whether [`Self::on_idle`] has work, so that the executor can
    /// skip entering the cleanup scope and accounting for it when it has
    /// none. [`Self::on_idle`] runs only when this returns `true`.
    #[inline(always)]
    fn wants_idle(&self) -> bool {
        false
    }

    /// Invoked each time a round leaves no task queue runnable while the root
    /// future is still pending and [`Self::wants_idle`] returns `true`, before
    /// any [`Self::spin_poll`] or park.
    ///
    /// It runs in the default queue, inside the cleanup scope destructors
    /// get, and its runtime is charged to that queue and to the executor as
    /// a slice's would be, under the guard [`Self::enter_slice`] returns,
    /// even when it unwinds. Unlike [`Self::before_park`], it may wake,
    /// spawn, or cancel tasks: if a queue is runnable once it returns, the
    /// executor neither spins nor parks but starts another round.
    #[inline(always)]
    fn on_idle(&self) {}

    /// Invoked after closing any open preempted window and immediately before
    /// the idle-park emptiness check and blocking [`Self::react`].
    ///
    /// Implementations must not enqueue local tasks onto this executor inside
    /// `before_park`; doing so violates the empty-heap precondition checked
    /// immediately before blocking `react`.
    #[inline(always)]
    fn before_park(&self) {}

    /// Invoked inside the executor's shutdown cleanup context immediately
    /// before marking the task registry as shutting down.
    fn on_shutdown(&self) {}
}

/// What a pass over the task queues left behind.
///
/// The caller parks on this, and parking is only correct on `Idle`. Work
/// behind an active queue is the executor's own: no I/O completion is coming
/// for it and no peer will signal the wakeup notifier, so a sleep entered by
/// mistake ends only if some unrelated event happens to arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskQueueRun {
    /// A queue is still runnable, whether or not this pass got to it.
    Runnable,
    /// Nothing is left to run.
    Idle,
}

static NEXT_EXECUTOR_ID: AtomicUsize = AtomicUsize::new(1);

/// Globally unique, linear identifier token for a [`CoreExecutor`].
///
/// Allocated monotonically starting at `1` (never returning `0` or
/// `usize::MAX`) and consumed by [`CoreExecutor::new`] so no two executors,
/// concurrently or across lifetimes, can ever share an ID. This prevents safe
/// code from causing cross-thread ID collisions in [`ForeignWake`](crate::task::ForeignWake)
/// implementations backed by [`CoreContext::current_id`].
#[derive(Debug, PartialEq, Eq)]
pub struct ExecutorId(usize);

impl ExecutorId {
    /// Attempts to allocate a fresh, globally unique executor ID, returning
    /// `None` if the monotonic `1..usize::MAX` ID space is exhausted.
    pub fn try_allocate() -> Option<Self> {
        let mut current = NEXT_EXECUTOR_ID.load(Ordering::Relaxed);
        loop {
            if current == usize::MAX {
                return None;
            }
            let next = current + 1;
            match NEXT_EXECUTOR_ID.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(current)),
                Err(observed) => current = observed,
            }
        }
    }

    /// Allocates a fresh, globally unique executor ID.
    ///
    /// # Panics
    /// Panics if the `1..usize::MAX` ID space is exhausted.
    pub fn allocate() -> Self {
        Self::try_allocate().expect("executor ID space exhausted")
    }

    /// Returns the underlying numeric executor ID (for wiring platform
    /// resources such as sleep notifiers or stall detectors before moving the
    /// token into [`CoreExecutor::new`]).
    #[inline(always)]
    pub fn as_usize(&self) -> usize {
        self.0
    }
}

/// OS-agnostic single-core cooperative executor engine parameterized over `B`.
pub struct CoreExecutor<B: ExecutorBackend> {
    context: CoreContext<B>,
}

impl<B: ExecutorBackend> fmt::Debug for CoreExecutor<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreExecutor")
            .field("context", &self.context)
            .finish()
    }
}

impl<B: ExecutorBackend> CoreExecutor<B> {
    /// Creates an initialized executor with its default queue (`index = 0`).
    pub fn new(
        id: ExecutorId,
        preempt_timer: Duration,
        spin_before_park: Option<Duration>,
        backend: B,
    ) -> Self {
        let id = id.as_usize();
        let queues = Rc::new(RefCell::new(ExecutorQueues::new(
            preempt_timer,
            spin_before_park,
        )));
        let tasks = Rc::new(CoreTaskRegistry::new(WeakCoreContext::new(
            id, &queues, &backend,
        )));
        let default_queue = TaskQueue::new(
            TaskQueueHandle::default(),
            "default",
            Shares::Static(1000),
            Latency::NotImportant,
            id,
            &tasks,
            backend.clock(),
        );
        queues
            .borrow_mut()
            .available_executors
            .insert(0, default_queue);
        Self {
            context: CoreContext {
                queues,
                tasks,
                id,
                backend,
            },
        }
    }

    /// Returns this executor's unique identifier.
    #[inline]
    pub fn id(&self) -> usize {
        self.context.id
    }

    /// Returns a reference to the underlying [`CoreContext`].
    #[inline]
    pub fn context(&self) -> &CoreContext<B> {
        &self.context
    }

    /// Returns a reference to the platform backend.
    #[inline]
    pub fn backend(&self) -> &B {
        &self.context.backend
    }

    /// Creates a new task queue on this executor.
    pub fn create_task_queue<S>(&self, shares: Shares, latency: Latency, name: S) -> TaskQueueHandle
    where
        S: Into<String>,
    {
        self.context.create_task_queue(shares, latency, name)
    }

    /// Removes an idle non-default task queue from this executor.
    pub fn remove_task_queue(&self, handle: TaskQueueHandle) -> Result<(), QueueErrorKind> {
        self.context.remove_task_queue(handle)
    }

    /// Spawns a `'static` task directly onto this executor's default (or
    /// currently executing) queue and polls it once inline.
    pub fn spawn<T: 'static>(&self, future: impl Future<Output = T> + 'static) -> Task<T> {
        self.context.spawn_internal(future)
    }

    /// Spawns a `'static` task into a specific task queue without polling
    /// inline.
    pub fn spawn_into<T: 'static, F>(
        &self,
        future: F,
        handle: TaskQueueHandle,
    ) -> Result<Task<T>, QueueErrorKind>
    where
        F: Future<Output = T> + 'static,
    {
        self.context.spawn_into(future, handle)
    }

    /// Returns whether the backend signals that the current slice should yield.
    #[inline(always)]
    pub fn need_preempt(&self) -> bool {
        self.context.need_preempt()
    }

    fn preempt_timer_duration(&self) -> Duration {
        self.context.queues.borrow().preempt_timer_duration
    }

    fn spin_before_park(&self) -> Option<Duration> {
        self.context.queues.borrow().spin_before_park
    }

    /// Services task queues until preempted or until none is runnable.
    ///
    /// At least one slice is entered before `need_preempt` can end the round,
    /// and that first slice polls at least one task before `need_preempt` can
    /// break its loop, so a zero-duration or already-expired preempt timer
    /// cannot livelock the executor without making forward progress.
    ///
    /// This used to answer whether anything had run, which is a different
    /// question with the same shape: being interrupted before servicing a queue
    /// is not the same as having nothing to run, and the caller parks on the
    /// answer.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    fn run_task_queues(&self) -> TaskQueueRun {
        self.context.end_preempted_window();
        let mut ran_any = false;
        loop {
            self.context.backend.prepare_round_iteration();
            if ran_any && self.need_preempt() {
                return if self.context.queues.borrow().active_executors.is_empty() {
                    TaskQueueRun::Idle
                } else {
                    TaskQueueRun::Runnable
                };
            }
            if !self.run_one_task_queue(ran_any) {
                return TaskQueueRun::Idle;
            }
            ran_any = true;
        }
    }

    /// Runs a single task queue, accounting for its runtime and vruntime.
    ///
    /// Computes the smallest vruntime out of all the active task queues. This
    /// value is used to set the vruntime of deactivated task queues when they
    /// are woken up.
    ///
    /// The guard that ends the run is armed before anything else runs: a
    /// queue's shares manager and the backend's slice guard (for example, stall
    /// detection) are user code, and a panic in either must not leave the run
    /// marked as under way. Neither callback runs while the queue is borrowed,
    /// so either may query the executor without hitting a `BorrowMutError`. The
    /// run is ended before the slice guard is dropped, since dropping that
    /// guard may report a stall through user code that can take a while, and
    /// the queue must not be charged for it. A run that unwinds drops the slice
    /// guard first.
    ///
    /// When `ran_in_round` is `false` (this is the first slice of the round),
    /// `need_preempt` does not cut the loop short before the first task is
    /// polled, guaranteeing forward progress even under a zero-duration or
    /// already-expired preempt timer. Clearing `yielded` before the first poll
    /// likewise prevents any setup callback from ending the slice before a
    /// runnable task is polled.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    fn run_one_task_queue(&self, ran_in_round: bool) -> bool {
        {
            let mut tq = self.context.queues.borrow_mut();
            tq.stats.scheduler_runs += 1;
            if tq.active_executors.is_empty() {
                return false;
            }
        }

        let time = self.context.backend.clock().now();

        let (queue, least_vruntime) = {
            let mut tq = self.context.queues.borrow_mut();
            let Some(queue) = tq.active_executors.pop() else {
                return false;
            };
            tq.active_executing = Some(queue.clone());
            tq.in_slice = true;
            (queue, tq.default_vruntime)
        };

        let mut run = scopeguard::guard(
            (queue, 0u64, None, false),
            |(queue, tasks_executed, preempted, completed)| {
                let preempted = preempted.map(|task| (task, least_vruntime));
                let elapsed = self
                    .context
                    .backend
                    .clock()
                    .now()
                    .saturating_duration_since(time);
                self.finish_task_queue_run(queue, elapsed, tasks_executed, preempted, !completed)
            },
        );
        TaskQueue::prepare_to_run(&run.0, time, &self.context.backend);

        let _slice_guard = if self.context.backend.wants_slice_guard() {
            let (index, name) = {
                let queue = run.0.borrow();
                (queue.stats.index, queue.name.clone())
            };
            self.context
                .backend
                .enter_slice(index, name, time, self.preempt_timer_duration())
        } else {
            None
        };
        let mut last = None;
        loop {
            if (ran_in_round || last.is_some()) && self.need_preempt() {
                run.2 = Some(last);
                break;
            }
            let mut queue_ref = run.0.borrow_mut();
            if last.is_none() {
                queue_ref.yielded = false;
            }
            let runnable = if queue_ref.yielded() {
                None
            } else {
                queue_ref.get_task()
            };
            drop(queue_ref);

            if let Some(r) = runnable {
                last = Some(r.address());
                {
                    let _scope = B::TaskHooks::enter_scope(r.raw_ptr(), "run");
                    r.run();
                }
                run.1 += 1;
            } else {
                if self.need_preempt() {
                    run.2 = Some(last);
                }
                break;
            }
        }
        run.3 = true;
        drop(run);
        true
    }

    /// Accounts a queue's run and returns it to the scheduler.
    ///
    /// Runs on unwind as well: a panicking task leaves its queue active, and a
    /// queue left active outside the heap is never pushed again, so the
    /// executor would park forever on its next `run`.
    ///
    /// `preempted` is set if `need_preempt` ended the run: the address of
    /// the task that was running, or `None` if it ended the run before any
    /// task was polled, and the least vruntime as the run began.
    /// The task polled last is remembered alongside any task a window opened
    /// earlier in the run already remembers, from a task's inline first poll.
    /// A queue whose only runnable is held stays runnable, so that it keeps
    /// the vruntime it was charged.
    ///
    /// Only a run that `need_preempt` ended can have a window open when it
    /// returns normally: a window opens during a run only when the timer fires
    /// in an inline poll, by a task or by cleanup as the run is set up, nothing
    /// polls the rings while tasks run, and so the run loop ends the run on
    /// `need_preempt` at its next check, which can come before it polls any
    /// task. A run that unwinds can end before that check, though, so whether
    /// the window holds the queue's only runnable is asked however the run
    /// ended.
    ///
    /// When charging the run overflows, every queue's vruntime is reset to
    /// zero and the heap rebuilt.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub(crate) fn finish_task_queue_run(
        &self,
        queue: Rc<RefCell<TaskQueue<B>>>,
        runtime: Duration,
        tasks_executed_this_loop: u64,
        preempted: Option<(Option<usize>, u64)>,
        unwinding: bool,
    ) {
        let (mut need_repush, vruntime) = {
            let mut state = queue.borrow_mut();
            let last_vruntime = state.account_vruntime(runtime);
            (state.is_active(), last_vruntime)
        };

        let mut tq = self.context.queues.borrow_mut();
        tq.active_executing = None;
        tq.in_slice = false;
        tq.stats.executor_runtime += runtime;
        tq.stats.tasks_executed += tasks_executed_this_loop;
        let vruntime = match vruntime {
            Some(x) => x,
            None => {
                tq.reset_vruntimes();
                0
            }
        };
        let displaced = if let Some((last, least)) = preempted {
            tq.preempted_last(&queue, last, least)
        } else {
            debug_assert!(
                tq.preempted.is_none() || unwinding,
                "a window opened in a slice that need_preempt did not end"
            );
            None
        };
        if !need_repush && tq.preempted.is_some() {
            let index = queue.borrow().index();
            if tq.preempted.as_ref().is_some_and(|p| p.holds_for(index)) {
                queue.borrow_mut().active = true;
                need_repush = true;
            }
        }

        if need_repush {
            tq.push_runnable(queue);
        }

        tq.default_vruntime = tq
            .active_executors
            .peek()
            .map(|x| x.borrow().vruntime)
            .unwrap_or(vruntime);
        drop(tq);
        if let Some(displaced) = displaced {
            self.context.requeue(displaced);
        }
    }

    /// Runs the backend's [`ExecutorBackend::on_idle`] in the default queue,
    /// charging its runtime, cleanup included, to that queue and to the
    /// executor, under a slice guard, on unwind as well. The guard is dropped
    /// before the runtime is charged, as a slice's is.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    fn run_idle(&self) {
        self.context.with_cleanup(None, || {
            let queue = self
                .context
                .queues
                .borrow()
                .active_executing
                .clone()
                .expect("the cleanup scope runs in a task queue");
            let time = self.context.backend.clock().now();
            scopeguard::defer! {
                let runtime = self
                    .context
                    .backend
                    .clock()
                    .now()
                    .saturating_duration_since(time);
                queue.borrow_mut().stats.runtime += runtime;
                let mut queues = self.context.queues.borrow_mut();
                queues.stats.executor_runtime += runtime;
                queues.stats.total_runtime += runtime;
            }
            let _slice_guard = if self.context.backend.wants_slice_guard() {
                let (index, name) = {
                    let queue = queue.borrow();
                    (queue.stats.index, queue.name.clone())
                };
                self.context
                    .backend
                    .enter_slice(index, name, time, self.preempt_timer_duration())
            } else {
                None
            };
            self.context.backend.on_idle();
        });
    }

    /// Runs the executor until `future` completes, returning its output.
    ///
    /// # Safety
    /// Internal invariant: `spawn_into_unchecked` spawns the non-`'static` root
    /// future onto the default queue. On both normal return and unwind,
    /// `_window` closes any open preempted window first, then `future`'s guard
    /// enters `with_cleanup(None, ...)` (so destructors that query
    /// `current_task_queue` or spawn work see the default queue with
    /// `in_slice = false`), calls `cancel_in_place` to drop `F` synchronously
    /// (the root task is never `RUNNING` once execution returns or unwinds
    /// here, because `PollGuard::drop` clears `RUNNING` and drops `F` before
    /// unwinding), and drops the `JoinHandle` to synchronously extract and drop
    /// any unread output `T`. The schedule closure captures only `'static`
    /// `Rc<Scheduler<B>>`, so no non-`'static` references can outlive `run`.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub fn run<T>(&self, future: impl Future<Output = T>) -> T {
        let run = |this: &Self| {
            let cx = &mut Context::from_waker(Waker::noop());

            let spin_before_park = self.spin_before_park().unwrap_or_default();

            let future = unsafe {
                this.context
                    .spawn_into_unchecked(future, TaskQueueHandle::default())
            }
            .unwrap()
            .detach();
            let mut future = scopeguard::guard(future, |future| {
                this.context.with_cleanup(None, || {
                    {
                        let _scope = B::TaskHooks::enter_scope(future.raw_ptr(), "cancel_in_place");
                        future.cancel_in_place();
                    }
                    {
                        let _scope =
                            B::TaskHooks::enter_scope(future.raw_ptr(), "drop_join_handle");
                        drop(future);
                    }
                });
            });
            let _window = scopeguard::guard((), |()| this.context.end_preempted_window());

            let mut pre_time = this.context.backend.clock().now();
            loop {
                if let Poll::Ready(t) = Pin::new(&mut *future).poll(cx) {
                    let cur_time = this.context.backend.clock().now();
                    this.context.queues.borrow_mut().stats.total_runtime +=
                        cur_time.saturating_duration_since(pre_time);
                    break t.unwrap();
                }

                this.context
                    .backend
                    .react(|| Some(this.preempt_timer_duration()), false)
                    .expect("Failed to poll io! This is actually pretty bad!");

                let queues = this.run_task_queues();

                let cur_time = this.context.backend.clock().now();
                this.context.queues.borrow_mut().stats.total_runtime +=
                    cur_time.saturating_duration_since(pre_time);
                pre_time = cur_time;
                if queues == TaskQueueRun::Idle {
                    if let Poll::Ready(t) = Pin::new(&mut *future).poll(cx) {
                        break t.unwrap();
                    }
                    if this.context.backend.wants_idle() {
                        this.run_idle();
                    }
                    if this.context.queues.borrow().active_executors.is_empty() {
                        while !this.context.backend.spin_poll().unwrap() {
                            if spin_before_park.is_zero()
                                || this
                                    .context
                                    .backend
                                    .clock()
                                    .now()
                                    .saturating_duration_since(pre_time)
                                    >= spin_before_park
                            {
                                this.context.end_preempted_window();
                                this.context.backend.before_park();
                                debug_assert!(
                                    this.context.queues.borrow().active_executors.is_empty(),
                                    "parking with {} runnable task queues: nothing will wake us",
                                    this.context.queues.borrow().active_executors.len()
                                );
                                this.context
                                    .backend
                                    .react(|| None, true)
                                    .expect("Failed to park! This is actually pretty bad!");
                                break;
                            }
                        }
                    }
                    pre_time = this.context.backend.clock().now();
                }
            }
        };

        assert!(
            CoreContext::<B>::current_id().is_none(),
            "There is already an LocalExecutor running on this thread"
        );
        self.context.enter(|| run(self))
    }
}

impl<B: ExecutorBackend> Drop for CoreExecutor<B> {
    fn drop(&mut self) {
        let shutdown = || {
            self.context.backend.on_shutdown();
            self.context.tasks.request_shutdown();
        };
        self.context.with_cleanup(None, shutdown);
    }
}
