//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Task queues, vruntime accounting, and preempted-slice window state.

use alloc::{
    collections::{btree_map, BTreeMap, BinaryHeap, VecDeque},
    rc::Rc,
    string::String,
};
use core::{cell::RefCell, cmp::Ordering, fmt, mem, time::Duration};

use smallvec::SmallVec;

use crate::{
    executor::{
        context::CoreTaskRegistry, multitask, ExecutorBackend, ExecutorStats, Latency,
        TaskQueueHandle, TaskQueueStats,
    },
    shares::reciprocal_shares,
    time::{Clock, MonotonicInstant},
    Shares,
};

/// A single prioritized FIFO queue of runnable tasks within an executor.
pub struct TaskQueue<B: ExecutorBackend> {
    pub(crate) scheduler: Rc<multitask::Scheduler<B>>,
    /// Tasks retain scheduling metadata, while the queue owns runnable tasks.
    pub runnables: VecDeque<multitask::Runnable>,
    /// Whether this queue is currently resident in `active_executors`.
    pub active: bool,
    shares: Shares,
    /// Accumulated virtual runtime used by the min-heap scheduler.
    pub vruntime: u64,
    /// When this queue last entered the heap of runnable queues, by the
    /// executor's count of entries: between queues of equal vruntime, the
    /// one that entered first runs first.
    entry: u64,
    pub(crate) latency: Latency,
    /// Human-readable name assigned when the queue was created.
    pub name: String,
    last_adjustment: <B::Clock as Clock>::Instant,
    /// For dynamic shares classes and cooperative queue yielding.
    pub(crate) yielded: bool,
    pub(crate) stats: TaskQueueStats,
}

impl<B: ExecutorBackend> fmt::Debug for TaskQueue<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskQueue")
            .field("active", &self.active)
            .field("vruntime", &self.vruntime)
            .field("entry", &self.entry)
            .field("latency", &self.latency)
            .field("name", &self.name)
            .field("yielded", &self.yielded)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

/// Impl a custom order so we use a min-heap: the least vruntime first, and
/// between queues of equal vruntime the one that entered the heap first.
///
/// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
impl<B: ExecutorBackend> Ord for TaskQueue<B> {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .vruntime
            .cmp(&self.vruntime)
            .then_with(|| other.entry.cmp(&self.entry))
    }
}

impl<B: ExecutorBackend> PartialOrd for TaskQueue<B> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Equal exactly when `Ord` finds them equal.
impl<B: ExecutorBackend> PartialEq for TaskQueue<B> {
    fn eq(&self, other: &Self) -> bool {
        self.vruntime == other.vruntime && self.entry == other.entry
    }
}

impl<B: ExecutorBackend> Eq for TaskQueue<B> {}

impl<B: ExecutorBackend> TaskQueue<B> {
    /// The index this queue is registered under in the executor's queue map.
    ///
    /// Stored in each task's header so its schedule function can find the
    /// queue without capturing a reference to it.
    pub fn index(&self) -> usize {
        self.stats.index.index()
    }

    /// Creates a new task queue registered under `index`.
    ///
    /// Reads `clock.now()` after taking the initial `shares` sample so the
    /// first adjustment interval starts once the initial weight has been
    /// computed rather than before a potentially slow `SharesManager::shares()`
    /// call.
    pub fn new<S>(
        index: TaskQueueHandle,
        name: S,
        shares: Shares,
        latency: Latency,
        owner_id: usize,
        registry: &Rc<CoreTaskRegistry<B>>,
        clock: &B::Clock,
    ) -> Rc<RefCell<Self>>
    where
        S: Into<String>,
    {
        let reciprocal = reciprocal_shares(&shares);
        let last_adjustment = clock.now();
        Rc::new(RefCell::new(TaskQueue {
            scheduler: Rc::new(multitask::Scheduler::new(owner_id, registry)),
            runnables: VecDeque::new(),
            active: false,
            stats: TaskQueueStats::new(index, reciprocal),
            shares,
            vruntime: 0,
            entry: 0,
            latency,
            name: name.into(),
            last_adjustment,
            yielded: false,
        }))
    }

    /// Returns whether this queue is currently scheduled in `active_executors`.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Returns whether any live task (runnable, running, held, or parked)
    /// still belongs to this queue.
    pub(crate) fn has_live_tasks(&self) -> bool {
        self.scheduler.live_tasks() > 0
    }

    /// Pops the next runnable task from the front of this queue.
    pub(crate) fn get_task(&mut self) -> Option<multitask::Runnable> {
        self.runnables.pop_front()
    }

    /// Returns whether the currently running task requested a queue yield.
    pub(crate) fn yielded(&self) -> bool {
        self.yielded
    }

    /// Returns a cloned handle to this queue's internal scheduler.
    pub fn scheduler(&self) -> Rc<multitask::Scheduler<B>> {
        Rc::clone(&self.scheduler)
    }

    /// Prepares `queue` to run a slice at `now`, installing its latency
    /// requirements in `backend` and adjusting dynamic shares without holding a
    /// `RefCell` borrow on `queue` across user [`SharesManager`] callbacks.
    ///
    /// Releasing the borrow before invoking `adjustment_period` and `shares`
    /// allows custom [`SharesManager`] implementations to query the executor
    /// without hitting a `BorrowMutError`, and leaves the queue unborrowed if a
    /// callback panics. Clearing `yielded` after dynamic share callbacks return
    /// ensures a callback that manually marks the queue yielded cannot end the
    /// slice before a runnable task is polled.
    ///
    /// [`SharesManager`]: crate::SharesManager
    pub(crate) fn prepare_to_run(
        queue: &RefCell<Self>,
        now: <B::Clock as Clock>::Instant,
        backend: &B,
    ) {
        let (handle, latency, dynamic_shares) = {
            let mut queue_ref = queue.borrow_mut();
            let dynamic_shares = match &queue_ref.shares {
                Shares::Static(_) => {
                    queue_ref.yielded = false;
                    None
                }
                Shares::Dynamic(bm) => Some((Rc::clone(bm), queue_ref.last_adjustment)),
            };
            (queue_ref.stats.index, queue_ref.latency, dynamic_shares)
        };
        let _ = backend.enter_queue(handle, latency);
        if let Some((bm, last_adjustment)) = dynamic_shares {
            let updated = if now.saturating_duration_since(last_adjustment) > bm.adjustment_period()
            {
                Some(reciprocal_shares(&Shares::Dynamic(bm)))
            } else {
                None
            };
            let mut queue_ref = queue.borrow_mut();
            if let Some(reciprocal_shares) = updated {
                queue_ref.last_adjustment = now;
                queue_ref.stats.reciprocal_shares = reciprocal_shares;
            }
            queue_ref.yielded = false;
        }
    }

    /// Charges `delta` of runtime to this queue, scaled by its shares, and
    /// returns the new vruntime, or `None` when adding it would overflow.
    ///
    /// The scaling is done in 128 bits: at one share the product passes
    /// `u64::MAX` once a single run exceeds about 73 minutes, though the
    /// shifted result still fits. A delta too large to fit even then saturates.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub fn account_vruntime(&mut self, delta: Duration) -> Option<u64> {
        let delta_scaled =
            (u128::from(self.stats.reciprocal_shares).saturating_mul(delta.as_nanos()) >> 12)
                .try_into()
                .unwrap_or(u64::MAX);
        self.stats.runtime += delta;
        self.stats.queue_selected += 1;
        self.active = !self.runnables.is_empty();

        let vruntime = self.vruntime.checked_add(delta_scaled);
        if let Some(x) = vruntime {
            self.vruntime = x;
        }
        vruntime
    }
}

/// A task the window a preempted slice opens holds back: its address, and
/// its runnable while it is held.
///
/// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
#[derive(Debug)]
pub struct Held {
    /// The task's address. It identifies the task's runnable when it is
    /// queued again and is never dereferenced.
    pub task: usize,
    /// The task's runnable, held back from its queue until the window ends.
    pub runnable: Option<multitask::Runnable>,
}

/// The window a slice that `need_preempt` ended opens: the tasks whose polls
/// were under way when the preempt timer fired, held back so that the tasks
/// woken until the window ends go ahead of them.
///
/// A queue runs its tasks in the order they were woken. Such a task is woken
/// in the same reactor pass as the tasks whose wakes came during its slice,
/// or queued itself before that pass, so without the window it could run a
/// whole further slice ahead of tasks that have already waited one.
///
/// Those are the task the run loop polled last, and every task polled inline
/// by `spawn_local` during whose first poll the timer fired. The timer is
/// sampled around every inline poll, so only polls under way when it fired
/// see it fire: a chain of tasks each spawned in the poll of the one before,
/// as long as `spawn_local` calls nest within that first poll, never longer
/// for a deeper queue or a heavier load.
///
/// Opened when the slice ends, or earlier, as soon as an inline poll during
/// which the timer fired returns, and kept until the next round of task
/// queues starts, the executor parks, or `run` returns, whichever comes
/// first.
///
/// While it is open the rest of the slice can run and the reactor runs wakers,
/// and either can spawn. A task polled inline is remembered only if its first
/// poll did not finish it, and it is held, or matched and held when woken,
/// until the window ends, so its address stays its own. The last task can have
/// finished, though, and a task spawned in the reactor pass can then be
/// allocated at its address and be held back in its place. That is tolerated:
/// at most one live task has the address, a held runnable keeps its own address
/// alive so no other task can take it, and the cost falls on that one task. It
/// can wait longer than the pass: one taken for the last task is queued after
/// those polled inline, so it waits one slice per inline task released ahead of
/// it, which is one slice unless inline polls nest.
///
/// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
#[derive(Debug)]
pub struct Preempted {
    /// The tasks polled inline during whose polls the preempt timer fired,
    /// innermost first: the order their polls returned and they queued
    /// themselves.
    pub inline: SmallVec<[Held; 2]>,
    /// The task the run loop polled last, once the slice has ended.
    pub last: Option<Held>,
    /// The least vruntime of the runnable queues as the slice began.
    pub vruntime: u64,
    /// The index of the queue whose slice it is.
    pub queue: usize,
}

impl Preempted {
    /// Creates an empty preempted window for `queue` with baseline `vruntime`.
    pub fn new(vruntime: u64, queue: usize) -> Self {
        Self {
            inline: SmallVec::new(),
            last: None,
            vruntime,
            queue,
        }
    }

    /// The slot for the task at `task`, if the window remembers it.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    fn slot(&mut self, task: usize) -> Option<&mut Option<multitask::Runnable>> {
        self.inline
            .iter_mut()
            .chain(self.last.as_mut())
            .find(|held| held.task == task)
            .map(|held| &mut held.runnable)
    }

    /// Forgets the task at `task` if nothing of it is held, as it is about to
    /// be destroyed, so that a task allocated at its address later is not
    /// taken for it.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub(crate) fn forget(&mut self, task: usize) {
        self.inline
            .retain(|held| held.task != task || held.runnable.is_some());
        if self
            .last
            .as_ref()
            .is_some_and(|held| held.task == task && held.runnable.is_none())
        {
            self.last = None;
        }
    }

    /// Whether a runnable of the queue at `index` is held.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub(crate) fn holds_for(&self, index: usize) -> bool {
        self.inline
            .iter()
            .chain(self.last.as_ref())
            .filter_map(|held| held.runnable.as_ref())
            .any(|runnable| runnable.task_queue_index() == index)
    }
}

/// Scheduler queue collection and preempted-window state for a single executor.
pub struct ExecutorQueues<B: ExecutorBackend> {
    /// Runnable queues ordered as a min-heap by `(vruntime, entry)`.
    pub active_executors: BinaryHeap<Rc<RefCell<TaskQueue<B>>>>,
    /// All queues registered with the executor, indexed by queue handle.
    pub available_executors: BTreeMap<usize, Rc<RefCell<TaskQueue<B>>>>,
    /// Queue currently executing a slice or cleanup callback.
    pub active_executing: Option<Rc<RefCell<TaskQueue<B>>>>,
    pub(crate) executor_index: usize,
    /// Cached minimum vruntime of runnable queues.
    pub default_vruntime: u64,
    /// How many times a queue has entered `active_executors`: the next
    /// `TaskQueue::entry`. At one entry a nanosecond it would take 584 years
    /// to wrap.
    entries: u64,
    /// Open preempted-slice window, if any.
    pub preempted: Option<Preempted>,
    /// Whether a task queue's slice is running. Only then can a window open:
    /// the executor also polls tasks while it cleans up between runs and when
    /// it shuts down, with `active_executing` set but no slice spent.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub in_slice: bool,
    /// The index of the queue whose slice is running, while cleanup during
    /// that slice has made another queue the executing one, so that a window
    /// cleanup opens belongs to the slice that spent the time. It falls back
    /// to `usize::MAX`, which names no queue, if the slice's queue is borrowed
    /// when cleanup enters, and the end of the slice names it.
    pub slice_owner: Option<usize>,
    /// How many queues ask for each `Latency::Matters` duration, runnable or
    /// idle, so that the preempt timer follows the tightest of them without a
    /// scan.
    latencies: BTreeMap<Duration, usize>,
    pub(crate) preempt_timer_duration: Duration,
    default_preempt_timer_duration: Duration,
    pub(crate) spin_before_park: Option<Duration>,
    pub(crate) stats: ExecutorStats,
}

impl<B: ExecutorBackend> fmt::Debug for ExecutorQueues<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutorQueues")
            .field("active_executors", &self.active_executors.len())
            .field("available_executors", &self.available_executors.len())
            .field("executor_index", &self.executor_index)
            .field("default_vruntime", &self.default_vruntime)
            .field("entries", &self.entries)
            .field("preempted", &self.preempted)
            .field("in_slice", &self.in_slice)
            .field("slice_owner", &self.slice_owner)
            .field("preempt_timer_duration", &self.preempt_timer_duration)
            .field("spin_before_park", &self.spin_before_park)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl<B: ExecutorBackend> ExecutorQueues<B> {
    /// The default queue holds index 0, so queues created here are numbered
    /// from 1.
    pub fn new(preempt_timer_duration: Duration, spin_before_park: Option<Duration>) -> Self {
        ExecutorQueues {
            active_executors: BinaryHeap::new(),
            available_executors: BTreeMap::new(),
            active_executing: None,
            executor_index: 1,
            default_vruntime: 0,
            entries: 0,
            preempted: None,
            in_slice: false,
            slice_owner: None,
            latencies: BTreeMap::new(),
            preempt_timer_duration,
            default_preempt_timer_duration: preempt_timer_duration,
            spin_before_park,
            stats: ExecutorStats::new(),
        }
    }

    /// Counts the latency of a queue being created toward the preempt timer.
    pub(crate) fn add_latency(&mut self, latency: Latency) {
        if let Latency::Matters(d) = latency {
            *self.latencies.entry(d).or_insert(0) += 1;
            self.reevaluate_preempt_timer();
        }
    }

    /// Whether any `Latency::Matters` queue exists.
    pub(crate) fn latency_queues_exist(&self) -> bool {
        !self.latencies.is_empty()
    }

    /// Stops counting the latency of a queue being removed.
    pub(crate) fn remove_latency(&mut self, latency: Latency) {
        if let Latency::Matters(d) = latency {
            if let btree_map::Entry::Occupied(mut queues) = self.latencies.entry(d) {
                *queues.get_mut() -= 1;
                if *queues.get() == 0 {
                    queues.remove();
                }
            }
            self.reevaluate_preempt_timer();
        }
    }

    /// Sets the preempt timer to the tightest latency among the queues that
    /// exist, or to the default if that is tighter.
    ///
    /// An idle queue counts as much as a runnable one. Its next event can come
    /// due while another queue holds the CPU, and a timer in the wheel is
    /// noticed only in a reactor pass, which comes when the preempt timer
    /// ends the slice. Counting only runnable queues let a sleeping latency
    /// queue wait out the default timer.
    ///
    /// Runs when a queue is created or removed, the only times the answer can
    /// change, so nothing on the scheduling path pays for it.
    fn reevaluate_preempt_timer(&mut self) {
        let default = self.default_preempt_timer_duration;
        self.preempt_timer_duration = self
            .latencies
            .keys()
            .next()
            .map_or(default, |&tightest| tightest.min(default));
    }

    /// Takes the task at `task` from the back of `queue`, which is where a
    /// task that woke itself during its poll is when the poll returns: it is
    /// queued then, after anything it woke. A task that is not at the back
    /// did not queue itself, and its wake, if any, comes through `schedule`.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    fn take_from_back(
        queue: &Rc<RefCell<TaskQueue<B>>>,
        task: usize,
    ) -> Option<multitask::Runnable> {
        let mut state = queue.borrow_mut();
        if state
            .runnables
            .back()
            .is_some_and(|runnable| runnable.address() == task)
        {
            state.runnables.pop_back()
        } else {
            None
        }
    }

    /// Remembers a task polled inline by `spawn_local` during whose poll the
    /// preempt timer fired, and holds it if it woke itself, before its
    /// spawner queues anything after it. When inline polls nest, each one
    /// under way when the timer fired gets here as it returns, innermost
    /// first.
    ///
    /// Only within a slice: tasks polled inline while the executor cleans up
    /// between runs or shuts down spent no slice, and no run would end the
    /// window. A task polled inline by cleanup during a slice is found in the
    /// queue cleanup runs it in, and the window belongs to the slice's queue.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    #[cold]
    pub(crate) fn preempted_inline(&mut self, task: usize) {
        if !self.in_slice {
            return;
        }
        let Some(queue) = self.active_executing.clone() else {
            return;
        };
        let vruntime = self.default_vruntime;
        let index = self.slice_owner.unwrap_or_else(|| queue.borrow().index());
        let preempted = self
            .preempted
            .get_or_insert_with(|| Preempted::new(vruntime, index));
        let runnable = Self::take_from_back(&queue, task);
        preempted.inline.push(Held { task, runnable });
    }

    /// Remembers `task`, the task the run loop polled last in a slice of
    /// `queue` that `need_preempt` ended, if it polled any, and `vruntime`,
    /// the least vruntime as that slice began, and holds the task if it
    /// yielded. A slice that ended before it polled any task opens no window
    /// of its own, but keeps one that cleanup opened as it was set up.
    ///
    /// Charges `queue` one step past the slice and names it the window's
    /// queue, so that a queue the window wakes that was charged the same sorts
    /// ahead of it, whether it stays runnable or goes idle and is reactivated
    /// in the window. A run that unwinds is not charged the step, and needs
    /// none: the window ends with the run, before anything is placed in it.
    ///
    /// Returns a runnable held already for a last task, which a window that
    /// ends before the next round cannot have; the caller queues it once the
    /// queues are no longer borrowed rather than dropping it here, where its
    /// destructor would run user code under the borrow.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub(crate) fn preempted_last(
        &mut self,
        queue: &Rc<RefCell<TaskQueue<B>>>,
        task: Option<usize>,
        vruntime: u64,
    ) -> Option<multitask::Runnable> {
        if task.is_none() && self.preempted.is_none() {
            return None;
        }
        let runnable = task.and_then(|task| Self::take_from_back(queue, task));
        let index = {
            let mut state = queue.borrow_mut();
            state.vruntime = state.vruntime.saturating_add(1);
            state.index()
        };
        let preempted = self
            .preempted
            .get_or_insert_with(|| Preempted::new(vruntime, index));
        preempted.queue = index;
        let task = task?;
        preempted
            .last
            .replace(Held { task, runnable })
            .and_then(|held| held.runnable)
    }

    /// Ends the open window, if any, and hands it back.
    ///
    /// The window placed the queues it woke by their charge, which can be
    /// below the cached least vruntime, so that is lowered to the least
    /// vruntime of the runnable queues as the window ends. A queue activated
    /// after the window is placed behind the least runnable queue then, as
    /// one activated before it was.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub(crate) fn close_window(&mut self) -> Option<Preempted> {
        let preempted = self.preempted.take();
        if preempted.is_some() {
            if let Some(least) = self.active_executors.peek() {
                let least = least.borrow().vruntime;
                self.default_vruntime = self.default_vruntime.min(least);
            }
        }
        preempted
    }

    /// Holds `runnable` if the open window remembers its task, activating its
    /// queue as a wake would so the executor does not go idle while it is
    /// held, and hands it back otherwise.
    ///
    /// Returns a runnable the slot held already, which cannot happen while a
    /// task is queued at most once; the caller queues it once the queues are
    /// no longer borrowed rather than dropping it here.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    #[cold]
    pub fn hold(
        &mut self,
        queue: &Rc<RefCell<TaskQueue<B>>>,
        runnable: multitask::Runnable,
    ) -> Result<Option<multitask::Runnable>, multitask::Runnable> {
        let task = runnable.address();
        let displaced = match self
            .preempted
            .as_mut()
            .and_then(|preempted| preempted.slot(task))
        {
            Some(slot) => slot.replace(runnable),
            None => return Err(runnable),
        };
        self.maybe_activate(queue.clone());
        Ok(displaced)
    }

    /// The vruntime a queue that was idle is activated with.
    ///
    /// A queue is activated just behind the least vruntime of the runnable
    /// queues, so it waits for none of them to catch up and gains no credit
    /// for the time it slept. Between a preempted slice and the next round,
    /// though, that least vruntime already includes the slice, and a queue
    /// woken by an event that came during it would sort behind the preempted
    /// queue and wait a second slice. So in that window a queue is placed by
    /// the vruntime it has been charged, no earlier than it would have been
    /// placed when woken during the slice and no later than usual. Being
    /// placed by its own charge, a queue that used up its slice and slept
    /// gets nothing for it, and neither does one that ran a lot before it
    /// slept.
    ///
    /// The queue whose slice it was can be reactivated in the window too,
    /// when its slice ended on a task that awaited something and left it
    /// idle. The end of the slice charged it one step past the slice, so it
    /// sorts behind every queue the window woke that was charged no more than
    /// it, ties included, and it is placed between bounds one step behind the
    /// other queues' bounds: behind any queue the window placed at the
    /// earliest mark, and no further back than just behind the usual place,
    /// so that a queue with few shares is not held back by the charge for the
    /// slice it just spent any more than an idle queue is.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub fn activation_vruntime(&self, queue: &TaskQueue<B>) -> u64 {
        let usual = self.default_vruntime.saturating_add(1);
        let Some(preempted) = self.preempted.as_ref() else {
            return usual;
        };
        let woken = preempted
            .vruntime
            .min(self.default_vruntime)
            .saturating_add(1);
        if preempted.queue == queue.index() {
            return queue
                .vruntime
                .clamp(woken.saturating_add(1), usual.saturating_add(1));
        }
        queue.vruntime.clamp(woken, usual)
    }

    /// Activates `queue` if idle, assigning its activation vruntime and pushing
    /// it onto `active_executors`.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub fn maybe_activate(&mut self, queue: Rc<RefCell<TaskQueue<B>>>) {
        let mut state = queue.borrow_mut();
        if !state.is_active() {
            state.vruntime = self.activation_vruntime(&state);
            state.active = true;
            drop(state);
            self.push_runnable(queue);
        }
    }

    /// Resets every queue's vruntime to zero, as charging a run overflowed,
    /// and rebuilds the heap: the queues it holds now differ only by when
    /// they entered it, which the order it kept did not follow.
    #[cold]
    #[inline(never)]
    pub(crate) fn reset_vruntimes(&mut self) {
        for queue in self.available_executors.values() {
            queue.borrow_mut().vruntime = 0;
        }
        let heap = mem::take(&mut self.active_executors).into_vec();
        self.active_executors = BinaryHeap::from(heap);
    }

    /// Pushes `queue` onto the heap of runnable queues, behind every queue of
    /// the same vruntime already there, so that such queues run in the order
    /// they became runnable. That holds for a queue its slice leaves runnable
    /// too: it goes behind the queues of its vruntime that waited during the
    /// slice, not back to the place it had when the slice was picked.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    pub fn push_runnable(&mut self, queue: Rc<RefCell<TaskQueue<B>>>) {
        queue.borrow_mut().entry = self.entries;
        self.entries += 1;
        self.active_executors.push(queue);
    }
}
