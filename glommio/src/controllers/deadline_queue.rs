//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.

use crate::{
    channels::local_channel::{self, LocalReceiver, LocalSender},
    controllers::ControllerStatus,
    enclose,
    sync::wait_queue::{wake_each, WaitNode, WaitQueue},
    task, Latency, Shares, SharesManager, TaskQueueHandle,
};
use futures_lite::StreamExt;
use log::trace;
use pin_project::{pin_project, pinned_drop};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    future::Future,
    io,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

#[doc(inline)]
pub use glommio_core::controllers::DeadlineSource;

#[derive(Debug)]
/// Allows the priority of the [`DeadlineQueue`] to be temporarily bumped.
///
/// The priority is bumped for as long as this object is alive. This is useful
/// in situations where, despite having a deadline we may never want the
/// priority to fall too low.
///
/// This could be because a user started watching the process, a shutdown
/// sequence was initiated, etc.
///
/// [`DeadlineQueue`]: struct.DeadlineQueue.html
pub struct PriorityBump<T> {
    queue: Rc<InnerQueue<T>>,
}

impl<T> PriorityBump<T> {
    fn new(queue: Rc<InnerQueue<T>>) -> PriorityBump<T> {
        queue.bumps.set(queue.bumps.get() + 1);
        PriorityBump { queue }
    }
}

impl<T> Drop for PriorityBump<T> {
    fn drop(&mut self) {
        self.queue.bumps.set(self.queue.bumps.get() - 1);
    }
}

type QueueItem<T> = Rc<dyn DeadlineSource<Output = T>>;
type Request<T> = (u64, QueueItem<T>, LocalSender<T>);

/// One admitted item tracked by [`InnerQueue`] until the worker completes it
/// or the waiting caller cancels before sending.
#[derive(Debug)]
struct QueueEntry<T> {
    id: u64,
    expiration: Instant,
    source: QueueItem<T>,
}

/// Serializes `push_work` senders in strict FIFO admission order using direct
/// handoff so later callers cannot barge past a woken waiter into
/// `local_channel`.
#[derive(Debug)]
struct SendGate {
    locked: bool,
    waiters: WaitQueue<()>,
}

impl SendGate {
    fn new() -> Self {
        Self {
            locked: false,
            waiters: WaitQueue::new(),
        }
    }
}

/// Waits for a caller's FIFO turn to push an admitted item into the bounded
/// worker channel. Dropping before acquisition withdraws the entry and passes
/// any direct handoff on to the next waiter.
#[pin_project(PinnedDrop)]
#[derive(Debug)]
struct SendTurnWaiter<'a, T> {
    #[pin]
    node: WaitNode<()>,
    queue: &'a InnerQueue<T>,
    id: u64,
    acquired: bool,
}

impl<'a, T> Future for SendTurnWaiter<'a, T> {
    type Output = SendTurnGuard<'a, T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        debug_assert!(!*this.acquired, "SendTurnWaiter polled after completion");
        let node = this.node.as_ref();

        let mut prepared: Option<Waker> = None;
        loop {
            let mut gate = this.queue.send_gate.borrow_mut();

            if node.take_woken() {
                debug_assert!(gate.locked, "direct handoff must keep send gate locked");
                debug_assert!(!node.is_parked());
                *this.acquired = true;
                drop(gate);
                let guard = SendTurnGuard {
                    queue: this.queue,
                    id: *this.id,
                    sent: false,
                };
                drop(prepared);
                return Poll::Ready(guard);
            }

            if !gate.locked {
                debug_assert!(gate.waiters.is_empty());
                debug_assert!(!node.is_parked());
                gate.locked = true;
                *this.acquired = true;
                drop(gate);
                let guard = SendTurnGuard {
                    queue: this.queue,
                    id: *this.id,
                    sent: false,
                };
                drop(prepared);
                return Poll::Ready(guard);
            }

            if let Some(waker) = prepared.take() {
                let displaced = gate.waiters.park_with(node, waker);
                drop(gate);
                drop(displaced);
                return Poll::Pending;
            }
            if !node.is_parked() {
                let displaced = gate.waiters.park_with(node, Waker::noop().clone());
                debug_assert!(displaced.is_none());
            }
            if node.will_wake(cx.waker()) {
                return Poll::Pending;
            }
            drop(gate);
            prepared = Some(cx.waker().clone());
        }
    }
}

#[pinned_drop]
impl<T> PinnedDrop for SendTurnWaiter<'_, T> {
    /// Cancels this waiter if it has not yet acquired the send turn.
    ///
    /// # Safety
    ///
    /// When `this.node.is_parked()` holds, `self` is pinned (`Pin<&mut Self>`)
    /// and `node` is structurally pinned (`#[pin]`), so `node`'s address has
    /// not moved since [`Self::poll`] linked it into
    /// `this.queue.send_gate.waiters` (the only wait queue `node` is ever
    /// parked in). Calling `gate.waiters.cancel(this.node.as_ref())` under the
    /// mutable borrow of `send_gate` unlinks `node` before `SendTurnWaiter`'s
    /// storage and intrusive link are dropped.
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if *this.acquired {
            return;
        }
        if this.node.is_parked() {
            let mut gate = this.queue.send_gate.borrow_mut();
            unsafe { gate.waiters.cancel(this.node.as_ref()) };
            drop(gate);
            let waker = this.node.take_waker();
            let removed = this.queue.take_entry(*this.id);
            drop(waker);
            drop(removed);
        } else {
            let handoff = this
                .node
                .is_woken()
                .then(|| scopeguard::guard((), |()| this.queue.release_send_turn()));
            let removed = this.queue.take_entry(*this.id);
            drop(handoff);
            drop(removed);
        }
    }
}

/// Holds the FIFO send turn while pushing an admitted item into the bounded
/// worker channel. Dropping before [`Self::mark_sent`] withdraws the entry
/// before handing the turn to the next waiter.
#[derive(Debug)]
struct SendTurnGuard<'a, T> {
    queue: &'a InnerQueue<T>,
    id: u64,
    sent: bool,
}

impl<T> SendTurnGuard<'_, T> {
    fn mark_sent(&mut self) {
        self.sent = true;
    }
}

impl<T> Drop for SendTurnGuard<'_, T> {
    fn drop(&mut self) {
        let handoff = scopeguard::guard((), |()| self.queue.release_send_turn());
        let removed = (!self.sent)
            .then(|| self.queue.take_entry(self.id))
            .flatten();
        drop(handoff);
        drop(removed);
    }
}

#[derive(Debug)]
struct InnerQueue<T> {
    queue: RefCell<VecDeque<QueueEntry<T>>>,
    next_id: Cell<u64>,
    send_gate: RefCell<SendGate>,
    _last_adjusted: Cell<Instant>,
    last_shares: Cell<usize>,
    accumulated_error: Cell<f64>,
    adjustment_period: Duration,
    last_error: Cell<f64>,
    /// How many [`PriorityBump`]s are alive: the floor holds until the last
    /// one is dropped.
    bumps: Cell<usize>,

    state: Cell<ControllerStatus>,
}

impl<T> SharesManager for InnerQueue<T> {
    /// PI controller for shares.
    ///
    /// We are not dealing with the derivative constant here: it is too risky
    /// given the generic nature of the processes under control.
    ///
    /// The variable we are controlling is the speed at which the units are
    /// processed. Also, because we don't know what units are and different
    /// items in the queue may have different magnitudes we need to work
    /// with normalized units.
    ///
    /// The error is the difference between our effective speed and the desired
    /// speed:
    ///
    ///    e(t) = units_expected/delta_t -  units_processed/ delta_t,
    ///
    ///  and because we are normalizing:
    ///
    ///    e(t) = 1/delta_t * (1 - units_processed / units_expected)
    ///
    ///  The controller output is then:
    ///
    ///    u(t) = Kp * e(t) + Ki + Integral{0, t} e(t)
    ///
    ///  There are a couple of practical problems with that.
    ///
    ///  * The first is that the output of the controller would be zero if we
    ///    there are no error
    ///  * The second is that our integral term would accumulate errors that may
    ///    not be comparable as we accumulate artifacts of the delta_t
    ///    calculation (as we'll never in practice keep delta_t constant)
    ///
    ///  The way we'll solve this is by expressing an alternate error E(T) which
    /// is  essentially the integral of e(t) in time:
    ///
    ///    E(t) = 1 - units_processed / units_expected.
    ///
    ///  That is easy to compute, as it is essentially the total count of units
    /// for  all items in the queue, both processed and expected.
    ///
    ///  We can now express our output function as the derivative of U(t), the
    /// output  function for the integral of the error:
    ///
    ///    u(t) = d(U(t)) / dt = Kp * dE(t) /dt + Ki * E(t)
    ///
    ///  Now we are calculating how many shares should be added or removed to
    /// the  last output, and not how much the shares should be. It also
    /// eliminates any  dependency on time when calculating the error which
    /// increases resiliency.
    ///
    ///  An item with a zero `expected_duration` has no time to divide: it is
    /// due at once, so all of its units are expected, which is the value the
    /// time fraction reaches for any item as its remaining time runs out.
    ///
    ///  When `expected < 0.01`, too little time has elapsed for a meaningful
    /// PI step, so the previous output is preserved while still respecting
    /// [`Self::min_shares`] (including any active [`PriorityBump`]).
    #[allow(no_comments_allowed)]
    fn shares(&self) -> usize {
        if let ControllerStatus::Disabled(shares) = self.state.get() {
            return shares;
        }

        let queue = self.queue.borrow();
        let mut expected = 0.0;
        let mut processed = 0.0;
        let now = Instant::now();

        for entry in queue.iter() {
            let remaining_time = entry.expiration.saturating_duration_since(now);
            trace!(
                "Remaining time for this source: {remaining_time:#?}, total_units {}",
                entry.source.total_units()
            );
            let expected_duration = entry.source.expected_duration();
            let time_fraction = if expected_duration.is_zero() {
                1.0
            } else {
                1.0 - (remaining_time.as_secs_f64() / expected_duration.as_secs_f64())
            };
            if remaining_time.as_nanos() == 0
                && now.saturating_duration_since(entry.expiration).as_secs() > 5
            {
                // already too late, bump it up hard
                self.last_shares.set(1000);
                return 1000;
            }
            expected += entry.source.total_units() as f64 * time_fraction;
            processed += entry.source.processed_units() as f64;
        }

        // so little time has passed we can't really make any useful prediction
        if expected < 0.01 {
            return self.last_shares.get().max(self.min_shares());
        }

        let error = 1.0 - processed / expected;
        let accumulated_error = self.accumulated_error.get();
        let acc = accumulated_error + error;
        self.accumulated_error.set(acc);
        let delta_error = error - self.last_error.get();
        self.last_error.set(error);

        // How did we pick our constants:
        //  * As with any stable PI controller we want the bulk of our gain to come from
        //    P.
        //  * As we normalize the maximum error to 1 we know that the gain should be at
        //    most 1000
        //  * physically, Ki can be expressed as Kp / Tau where Tau is a time constant,
        //    roughly equivalent to how many periods need to pass for the integral term
        //    to generate the same gain as the proportional term. We set that to 6 so
        //    the controller is not too sluggish, which is around 1.5 seconds on the
        //    default 250ms adjustment period.
        //
        //  We can then write X + X/6 = 1000, and solving for X we have the constants
        // below
        let kp = 850.0;
        let ki = kp / 6.0;
        let dshares = ki * error + kp * delta_error;

        let mut shares = (dshares + self.last_shares.get() as f64) as isize;
        shares = std::cmp::min(shares, 1000);
        shares = std::cmp::max(shares, self.min_shares() as isize);
        let shares = shares as usize;

        trace!(
            "processed: {}. expected: {} error: {}, delta_error {} , kp term {}, ki term {}, \
             shares: {}",
            processed,
            expected,
            error,
            delta_error,
            ki * error,
            kp * delta_error,
            shares
        );
        self.last_shares.set(shares);
        shares
    }

    fn adjustment_period(&self) -> Duration {
        self.adjustment_period
    }
}

impl<T> InnerQueue<T> {
    fn new(adjustment_period: Duration) -> Self {
        let now = Instant::now();
        Self {
            queue: RefCell::new(VecDeque::new()),
            next_id: Cell::new(0),
            send_gate: RefCell::new(SendGate::new()),
            _last_adjusted: Cell::new(now),
            last_shares: Cell::new(1),
            accumulated_error: Cell::new(0.0),
            adjustment_period,
            last_error: Cell::new(0.0),
            bumps: Cell::new(0),
            state: Cell::new(ControllerStatus::Enabled),
        }
    }

    fn min_shares(&self) -> usize {
        if self.bumps.get() > 0 {
            250
        } else {
            1
        }
    }

    /// Items are served in order, so a deadline may not fall before that of
    /// an item still waiting. Items that finished or were withdrawn no longer
    /// constrain it.
    fn admit(&self, source: QueueItem<T>) -> io::Result<u64> {
        let expiration = Instant::now()
            .checked_add(source.expected_duration())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let mut queue = self.queue.borrow_mut();
        if queue
            .back()
            .is_some_and(|last| expiration < last.expiration)
        {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1));
        queue.push_back(QueueEntry {
            id,
            expiration,
            source,
        });
        Ok(id)
    }

    fn acquire_send_turn(&self, id: u64) -> SendTurnWaiter<'_, T> {
        SendTurnWaiter {
            node: WaitNode::new(()),
            queue: self,
            id,
            acquired: false,
        }
    }

    /// Releases the FIFO send turn, passing ownership directly to the next
    /// queued waiter if one exists so newcomers cannot barge ahead.
    ///
    /// Routes waking through [`wake_each`] so a panicking custom waker during
    /// unwind cannot trigger a double-panic abort.
    fn release_send_turn(&self) {
        let mut waker = {
            let mut gate = self.send_gate.borrow_mut();
            debug_assert!(gate.locked, "release_send_turn called while unlocked");
            if let Some(waker) = gate.waiters.wake_first() {
                Some(waker)
            } else {
                gate.locked = false;
                None
            }
        };
        wake_each(|| waker.take());
    }

    /// Detaches the entry with `id` from `queue` without running the source's
    /// destructor while `queue` is borrowed.
    fn take_entry(&self, id: u64) -> Option<QueueEntry<T>> {
        let mut queue = self.queue.borrow_mut();
        let at = queue.iter().position(|entry| entry.id == id)?;
        queue.remove(at)
    }

    /// Removes the completed item `id` after its action finishes (or unwinds),
    /// dropping the source outside the `RefCell` borrow.
    fn complete(&self, id: u64) {
        let removed = {
            let mut queue = self.queue.borrow_mut();
            let at = queue.iter().position(|entry| entry.id == id);
            debug_assert_eq!(
                at,
                Some(0),
                "completed item must be at the front of the queue"
            );
            at.and_then(|at| queue.remove(at))
        };
        drop(removed);
    }
}

#[derive(Debug)]
/// Glommio's scheduler is based on [`Shares`]: the more shares, the more
/// resources the task will receive.
///
/// There are situations however in which we don't want shares to grow too high:
/// for instance, a background process that is flushing a file to storage. If it
/// were to run at full speed, it would rob us of precious resources that we'd
/// rather dedicate to the rest of the application.
///
/// However, we don't want it to run too slowly either, as it may never
/// complete.
///
/// The "right amount" of shares is not even application dependent: it is time
/// dependent! As the load of the system changes, what is "too high" or "too
/// low" changes too.
///
/// The `DeadlineQueue` uses a feedback loop controller, not unlike the ones in
/// car's cruise controls to dynamically and automatically adjust shares so that
/// the process is slowed down using as few resources as possible but still
/// finishes before its deadline.
///
/// For example, you may want to flush a file and would like it to finish in
/// 10min because you have an agent that copies files every 10 minutes. You name
/// it!
///
/// Controlling processes is tricky, and you should keep some things in mind for
/// best results:
///
/// * Control loops have a set time. It takes a while for the system to
///   stabilize so this is better suited for long processes (Deadline is much
///   higher than the adjustment period)
/// * Control loops add overhead, so setting the adjustment period too low may
///   not be the best way to make sure that the deadline is much higher than the
///   adjustment period =)
/// * Control loops have *dead time*. In control theory, dead time is the time
///   that passes between the application of the control decision and its
///   effects being seen. In our case, the scheduler may not schedule us for a
///   long time, especially if the shares are low.
/// * Control loops work better the faster and smoother the response is. Let's
///   use an example flushing a file: you may be moving data to the file
///   internal buffers, but they are not *flushed* to the media. When the data
///   is finally flushed a giant bubble is inserted into the control loop. The
///   characteristics of the system will radically change. Contract that for
///   instance with O_DIRECT files, where writing to the file means writing to
///   the media: smooth and fast feedback!
///
///   The moral of the story is:
///    * do not use this with buffered files or other buffered sinks where the
///      real physical response is delayed
///    * do not set the adjustment period too low
///    * do not use this very short-lived processes.
///
/// To calculate the speed of the process, the needs of all elements in the
/// queue are considered.
///
/// Let's say, for instance, that you queue items A, B and C, each with 10,000
/// units finishing respectively in 1, 2 and 3 minutes. From the point of view
/// of the system, all units from A and B need to be flushed before C can start
/// so that is taken into account: the system needs to set its speed to 10,000
/// points per minute so that the entire queue is flushed in 3 minutes.
pub struct DeadlineQueue<T> {
    tq: TaskQueueHandle,
    sender: LocalSender<Request<T>>,
    _handle: task::join_handle::JoinHandle<()>,
    queue: Rc<InnerQueue<T>>,
}

impl<T: 'static> DeadlineQueue<T> {
    /// Creates a new `DeadlineQueue` with a given `name` and `adjustment
    /// period`
    ///
    /// Internally the `DeadlineQueue` spawns a new task queue with dynamic
    /// shares in which it will execute the tasks that were registered.
    ///
    /// # Examples
    /// ```
    /// use glommio::{controllers::DeadlineQueue, LocalExecutor};
    /// use std::time::Duration;
    ///
    /// let ex = LocalExecutor::default();
    ///
    /// ex.run(async {
    ///     DeadlineQueue::<usize>::new("example", Duration::from_millis(250));
    /// });
    /// ```
    #[allow(no_comments_allowed)]
    pub fn new(name: &'static str, adjustment_period: Duration) -> DeadlineQueue<T> {
        let queue = Rc::new(InnerQueue::new(adjustment_period));
        // We could always dispatch into the latency queue, but since that effectively
        // means putting requests in a different io_uring we'll avoid doing that
        // unless the process is very sensitive. Because of dead time it
        // wouldn't be a bad idea to even have a minimum here. But we'll just
        // document it and leave it to the user.
        let lat = {
            if adjustment_period < Duration::from_millis(100) {
                Latency::Matters(adjustment_period)
            } else {
                Latency::NotImportant
            }
        };

        let tq = crate::executor().create_task_queue(Shares::Dynamic(queue.clone()), lat, name);
        let (sender, receiver): (LocalSender<Request<T>>, LocalReceiver<Request<T>>) =
            local_channel::new_bounded(1);

        let queue_weak = Rc::downgrade(&queue);

        let handle = crate::spawn_local_into(
            enclose! { (queue_weak) async move {
                let mut stream = receiver.stream();
                while let Some((id, request, reply)) = stream.next().await {
                    let complete = scopeguard::guard((), |()| {
                        if let Some(queue) = queue_weak.upgrade() {
                            queue.complete(id);
                        }
                    });
                    let res = request.action().await;
                    drop(complete);
                    if reply.try_send(res).is_err() {
                        trace!("the caller stopped waiting for its result");
                    }
                }
                let removal = crate::spawn_local_into(
                    async move {
                        if let Err(err) = crate::executor().remove_task_queue(tq) {
                            trace!("the deadline queue kept its task queue: {err}");
                        }
                    },
                    TaskQueueHandle::default(),
                );
                if let Ok(removal) = removal {
                    removal.detach();
                }
            }},
            tq,
        )
        .unwrap()
        .detach();

        DeadlineQueue {
            tq,
            sender,
            _handle: handle,
            queue,
        }
    }

    /// Pushes a new [`DeadlineSource`] into this queue
    ///
    /// Returns an [`io::Result`] wrapping the result of the operation.
    ///
    /// # Examples:
    ///
    /// ```
    /// use futures_lite::{future::ready, Future};
    /// use glommio::{
    ///     controllers::{DeadlineQueue, DeadlineSource},
    ///     LocalExecutor,
    /// };
    /// use std::{io, pin::Pin, rc::Rc, time::Duration};
    ///
    /// struct Example {}
    ///
    /// impl DeadlineSource for Example {
    ///     type Output = usize;
    ///
    ///     fn expected_duration(&self) -> Duration {
    ///         Duration::from_secs(1)
    ///     }
    ///
    ///     fn action(self: Rc<Self>) -> Pin<Box<dyn Future<Output = Self::Output> + 'static>> {
    ///         Box::pin(ready(1))
    ///     }
    ///
    ///     fn total_units(&self) -> u64 {
    ///         1
    ///     }
    ///
    ///     fn processed_units(&self) -> u64 {
    ///         1
    ///     }
    /// }
    ///
    /// let ex = LocalExecutor::default();
    ///
    /// ex.run(async {
    ///     let mut queue = DeadlineQueue::new("example", Duration::from_millis(250));
    ///     let res = queue.push_work(Rc::new(Example {})).await;
    ///     assert_eq!(res.unwrap(), 1);
    /// });
    /// ```
    pub async fn push_work(&self, source: Rc<dyn DeadlineSource<Output = T>>) -> io::Result<T> {
        let id = self.queue.admit(source.clone())?;
        let (reply, response) = local_channel::new_bounded(1);
        {
            let mut turn = self.queue.acquire_send_turn(id).await;
            self.sender.send((id, source, reply)).await?;
            turn.mark_sent();
        }
        response
            .recv()
            .await
            .ok_or_else(|| io::Error::other("no response from response channel"))
    }

    /// Returns the TaskQueueHandle associated with this controller
    ///
    /// The task queue is removed once this controller is dropped and the
    /// action in flight, if any, has finished.
    pub fn task_queue(&self) -> TaskQueueHandle {
        self.tq
    }

    /// Temporarily bumps the priority of this DeadlineQueue
    ///
    /// The bump happens by making sure that the shares never fall below
    /// a minimum (250). If the output of the controller is already higher than
    /// that then this has no effect.
    pub fn bump_priority(&self) -> PriorityBump<T> {
        PriorityBump::new(self.queue.clone())
    }

    /// Disables the controller.
    ///
    /// Instead, the process being controlled will now have static shares
    /// defined by the `shares` argument (between 1 and 1000).
    pub fn disable(&self, mut shares: usize) {
        shares = std::cmp::min(shares, 1000);
        shares = std::cmp::max(shares, 1);
        self.queue.state.set(ControllerStatus::Disabled(shares));
    }

    /// Enables the controller.
    ///
    /// This is a no-op if the controller was already enabled. If it had been
    /// manually disabled then it moves back to automatic mode.
    pub fn enable(&self) {
        self.queue.state.set(ControllerStatus::Enabled);
    }

    /// Queries the controller for its status.
    ///
    /// The possible statuses are defined by the [`ControllerStatus`] enum
    ///
    /// [`ControllerStatus`]: enum.ControllerStatus.html
    pub fn status(&self) -> ControllerStatus {
        self.queue.state.get()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    struct Tagged(u32, Duration);

    impl DeadlineSource for Tagged {
        type Output = u32;

        fn expected_duration(&self) -> Duration {
            Duration::from_secs(1)
        }

        fn action(self: Rc<Self>) -> Pin<Box<dyn Future<Output = u32> + 'static>> {
            Box::pin(async move {
                crate::timer::sleep(self.1).await;
                self.0
            })
        }

        fn total_units(&self) -> u64 {
            1
        }

        fn processed_units(&self) -> u64 {
            0
        }
    }

    /// Finishes at once, so only its deadline matters to the queue.
    struct Due(Duration);

    impl DeadlineSource for Due {
        type Output = u32;

        fn expected_duration(&self) -> Duration {
            self.0
        }

        fn action(self: Rc<Self>) -> Pin<Box<dyn Future<Output = u32> + 'static>> {
            Box::pin(async { 0 })
        }

        fn total_units(&self) -> u64 {
            1
        }

        fn processed_units(&self) -> u64 {
            0
        }
    }

    /// Records that its action ran to completion rather than being dropped.
    struct Finishes(Rc<Cell<bool>>);

    impl DeadlineSource for Finishes {
        type Output = u32;

        fn expected_duration(&self) -> Duration {
            Duration::from_secs(1)
        }

        fn action(self: Rc<Self>) -> Pin<Box<dyn Future<Output = u32> + 'static>> {
            Box::pin(async move {
                crate::timer::sleep(Duration::from_millis(20)).await;
                self.0.set(true);
                0
            })
        }

        fn total_units(&self) -> u64 {
            1
        }

        fn processed_units(&self) -> u64 {
            0
        }
    }

    /// Deterministic source whose action records when it starts and optionally
    /// waits for an explicit gate signal before completing.
    struct Controlled {
        id: u32,
        duration: Duration,
        started: Rc<RefCell<Vec<u32>>>,
        gate: Option<LocalReceiver<()>>,
    }

    impl Controlled {
        fn gated(
            id: u32,
            duration: Duration,
            started: Rc<RefCell<Vec<u32>>>,
        ) -> (Rc<Self>, LocalSender<()>) {
            let (tx, rx) = local_channel::new_bounded(1);
            let item = Rc::new(Self {
                id,
                duration,
                started,
                gate: Some(rx),
            });
            (item, tx)
        }

        fn immediate(id: u32, duration: Duration, started: Rc<RefCell<Vec<u32>>>) -> Rc<Self> {
            Rc::new(Self {
                id,
                duration,
                started,
                gate: None,
            })
        }
    }

    impl DeadlineSource for Controlled {
        type Output = u32;

        fn expected_duration(&self) -> Duration {
            self.duration
        }

        fn action(self: Rc<Self>) -> Pin<Box<dyn Future<Output = u32> + 'static>> {
            Box::pin(async move {
                self.started.borrow_mut().push(self.id);
                if let Some(rx) = &self.gate {
                    let _ = rx.recv().await;
                }
                self.id
            })
        }

        fn total_units(&self) -> u64 {
            1
        }

        fn processed_units(&self) -> u64 {
            0
        }
    }

    struct WakeCounter(std::sync::atomic::AtomicUsize);

    impl std::task::Wake for WakeCounter {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    async fn yield_until(mut cond: impl FnMut() -> bool) {
        for _ in 0..1000 {
            if cond() {
                return;
            }
            crate::executor().yield_task_queue_now().await;
        }
        panic!("condition was not met after 1000 yields");
    }

    /// Regression test: a later caller must not barge past a woken parked
    /// sender and corrupt `InnerQueue.queue` when the earlier caller cancels.
    #[test]
    fn a_barging_push_does_not_bypass_a_waiting_push_or_corrupt_the_queue() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<u32>::new(
                "fifo-cancel",
                Duration::from_millis(250),
            ));
            let started = Rc::new(RefCell::new(Vec::new()));

            let (item1, tx1) = Controlled::gated(1, Duration::from_secs(10), started.clone());
            let first = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item1).await
            }})
            .detach();
            yield_until(|| started.borrow().as_slice() == [1]).await;

            let (item2, tx2) = Controlled::gated(2, Duration::from_secs(20), started.clone());
            let second = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item2).await
            }})
            .detach();
            yield_until(|| queue.sender.is_full()).await;

            let item3 = Controlled::immediate(3, Duration::from_secs(30), started.clone());
            let mut third = Box::pin(queue.push_work(item3));
            let wakes3 = std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let waker3 = std::task::Waker::from(wakes3.clone());
            let mut cx3 = std::task::Context::from_waker(&waker3);
            assert!(third.as_mut().poll(&mut cx3).is_pending());
            assert_eq!(queue.queue.queue.borrow().len(), 3);

            tx1.try_send(()).unwrap();
            yield_until(|| started.borrow().as_slice() == [1, 2]).await;
            assert!(
                wakes3.0.load(std::sync::atomic::Ordering::Relaxed) >= 1,
                "third sender should have been woken when slot opened"
            );
            assert!(!queue.sender.is_full());

            let item4 = Controlled::immediate(4, Duration::from_secs(60), started.clone());
            let fourth = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item4).await
            }})
            .detach();
            yield_until(|| queue.queue.queue.borrow().len() == 3).await;

            tx2.try_send(()).unwrap();
            assert_eq!(first.await.unwrap().unwrap(), 1);
            assert_eq!(second.await.unwrap().unwrap(), 2);
            for _ in 0..4 {
                crate::executor().yield_task_queue_now().await;
            }

            drop(third);
            assert_eq!(fourth.await.unwrap().unwrap(), 4);
            assert_eq!(*started.borrow(), vec![1, 2, 4]);

            assert!(
                queue.queue.queue.borrow().is_empty(),
                "completed item stayed stuck in InnerQueue.queue"
            );
            assert!(
                queue.queue.shares() < 1000,
                "empty queue should not have shares pinned at 1000"
            );
            queue
                .push_work(Rc::new(Due(Duration::from_secs(1))))
                .await
                .expect("queue admission was wedged by a stuck entry");
        });
    }

    /// Design guard: if a parked `SendTurnWaiter` is dropped while
    /// `InnerQueue.queue` is borrowed, unlinking the `WaitNode` before
    /// `take_entry` prevents `WaitNode::drop` from aborting the process.
    #[test]
    fn parked_send_turn_waiter_unlinks_before_borrowing_queue_on_drop() {
        let queue = InnerQueue::<u32>::new(Duration::from_millis(250));
        let id1 = queue.admit(Rc::new(Due(Duration::from_secs(10)))).unwrap();
        let id2 = queue.admit(Rc::new(Due(Duration::from_secs(20)))).unwrap();

        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);

        let mut first = Box::pin(queue.acquire_send_turn(id1));
        let Poll::Ready(mut guard1) = first.as_mut().poll(&mut cx) else {
            panic!("first caller should acquire uncontended send turn");
        };

        let mut second = Box::pin(queue.acquire_send_turn(id2));
        assert!(second.as_mut().poll(&mut cx).is_pending());

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _borrow = queue.queue.borrow();
            drop(second);
        }));
        assert!(result.is_err());
        assert!(queue.send_gate.borrow().waiters.is_empty());

        guard1.mark_sent();
        drop(guard1);
        assert!(!queue.send_gate.borrow().locked);
        queue.complete(id1);
        let _ = queue.take_entry(id2);
    }

    /// Design guard: a panicking custom waker woken from `release_send_turn`
    /// while already unwinding is suppressed by `wake_each` instead of
    /// triggering a double-panic abort.
    #[test]
    fn release_send_turn_suppresses_waker_panic_during_unwind() {
        struct PanicWaker;
        impl std::task::Wake for PanicWaker {
            fn wake(self: std::sync::Arc<Self>) {
                panic!("waker exploded");
            }
        }

        let queue = InnerQueue::<u32>::new(Duration::from_millis(250));
        let id1 = queue.admit(Rc::new(Due(Duration::from_secs(10)))).unwrap();
        let id2 = queue.admit(Rc::new(Due(Duration::from_secs(20)))).unwrap();

        let noop = std::task::Waker::noop();
        let mut cx_noop = Context::from_waker(noop);
        let mut first = Box::pin(queue.acquire_send_turn(id1));
        let Poll::Ready(guard1) = first.as_mut().poll(&mut cx_noop) else {
            panic!("first caller should acquire uncontended send turn");
        };

        let bad_waker = std::task::Waker::from(std::sync::Arc::new(PanicWaker));
        let mut cx_bad = Context::from_waker(&bad_waker);
        let mut second = Box::pin(queue.acquire_send_turn(id2));
        assert!(second.as_mut().poll(&mut cx_bad).is_pending());

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = guard1;
            panic!("caller unwind");
        }));
        assert!(result.is_err());

        drop(second);
        assert!(queue.queue.borrow().is_empty());
        assert!(!queue.send_gate.borrow().locked);
    }

    /// Regression test: concurrent `push_work` callers execute in strict FIFO
    /// admission order even when a later caller arrives before a woken waiter
    /// is polled.
    #[test]
    fn concurrent_pushes_execute_in_strict_fifo_admission_order() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<u32>::new(
                "fifo-order",
                Duration::from_millis(250),
            ));
            let started = Rc::new(RefCell::new(Vec::new()));

            let (item1, tx1) = Controlled::gated(1, Duration::from_secs(10), started.clone());
            let first = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item1).await
            }})
            .detach();
            yield_until(|| started.borrow().as_slice() == [1]).await;

            let (item2, tx2) = Controlled::gated(2, Duration::from_secs(20), started.clone());
            let second = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item2).await
            }})
            .detach();
            yield_until(|| queue.sender.is_full()).await;

            let item3 = Controlled::immediate(3, Duration::from_secs(30), started.clone());
            let mut third = Box::pin(queue.push_work(item3));
            let wakes3 = std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let waker3 = std::task::Waker::from(wakes3.clone());
            let mut cx3 = std::task::Context::from_waker(&waker3);
            assert!(third.as_mut().poll(&mut cx3).is_pending());

            tx1.try_send(()).unwrap();
            yield_until(|| started.borrow().as_slice() == [1, 2]).await;

            let item4 = Controlled::immediate(4, Duration::from_secs(40), started.clone());
            let fourth = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item4).await
            }})
            .detach();
            yield_until(|| queue.queue.queue.borrow().len() == 3).await;

            tx2.try_send(()).unwrap();
            assert_eq!(first.await.unwrap().unwrap(), 1);
            assert_eq!(second.await.unwrap().unwrap(), 2);
            for _ in 0..4 {
                crate::executor().yield_task_queue_now().await;
            }

            assert_eq!(third.await.unwrap(), 3);
            assert_eq!(fourth.await.unwrap().unwrap(), 4);
            assert_eq!(*started.borrow(), vec![1, 2, 3, 4]);
            assert!(queue.queue.queue.borrow().is_empty());
        });
    }

    /// Regression test: `InnerQueue::shares` enforces the `PriorityBump`
    /// 250-share floor even when `expected < 0.01`, without permanently raising
    /// `last_shares` or overriding `ControllerStatus::Disabled`.
    #[test]
    fn a_priority_bump_holds_when_expected_is_below_threshold() {
        let queue = Rc::new(InnerQueue::<usize>::new(Duration::from_millis(250)));
        assert_eq!(queue.shares(), 1);

        let bump = PriorityBump::new(queue.clone());
        assert_eq!(queue.shares(), 250);
        drop(bump);
        assert_eq!(queue.shares(), 1);

        queue
            .admit(DeadlineSourceTest::new(Duration::from_secs(3600), 0))
            .unwrap();
        let first = PriorityBump::new(queue.clone());
        let second = PriorityBump::new(queue.clone());
        assert_eq!(queue.shares(), 250);
        drop(first);
        assert_eq!(queue.shares(), 250);
        drop(second);
        assert_eq!(queue.shares(), 1);

        let fresh = Rc::new(InnerQueue::<usize>::new(Duration::from_millis(250)));
        fresh
            .admit(DeadlineSourceTest::new(Duration::from_secs(3600), 1))
            .unwrap();
        let fresh_bump = PriorityBump::new(fresh.clone());
        assert_eq!(fresh.shares(), 250);
        drop(fresh_bump);
        assert_eq!(fresh.shares(), 1);

        queue.last_shares.set(500);
        let high = PriorityBump::new(queue.clone());
        assert_eq!(queue.shares(), 500);
        drop(high);
        assert_eq!(queue.shares(), 500);

        queue.state.set(ControllerStatus::Disabled(50));
        let disabled_bump = PriorityBump::new(queue.clone());
        assert_eq!(queue.shares(), 50);
        drop(disabled_bump);
    }

    /// Design guard: dropping a waiter that was already handed the FIFO send
    /// turn before being polled must pass the turn to the next waiter and
    /// withdraw its entry.
    #[test]
    fn cancelling_a_woken_send_turn_waiter_hands_off_to_the_next_waiter() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<u32>::new(
                "handoff-cancel",
                Duration::from_millis(250),
            ));
            let started = Rc::new(RefCell::new(Vec::new()));

            let (item1, tx1) = Controlled::gated(1, Duration::from_secs(10), started.clone());
            let first = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item1).await
            }})
            .detach();
            yield_until(|| started.borrow().as_slice() == [1]).await;

            let (item2, tx2) = Controlled::gated(2, Duration::from_secs(20), started.clone());
            let second = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item2).await
            }})
            .detach();
            yield_until(|| queue.sender.is_full()).await;

            let mut third = Box::pin(queue.push_work(Controlled::immediate(
                3,
                Duration::from_secs(30),
                started.clone(),
            )));
            let wakes3 = std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let waker3 = std::task::Waker::from(wakes3);
            let mut cx3 = std::task::Context::from_waker(&waker3);
            assert!(third.as_mut().poll(&mut cx3).is_pending());

            let mut fourth = Box::pin(queue.push_work(Controlled::immediate(
                4,
                Duration::from_secs(40),
                started.clone(),
            )));
            let wakes4 = std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let waker4 = std::task::Waker::from(wakes4.clone());
            let mut cx4 = std::task::Context::from_waker(&waker4);
            assert!(fourth.as_mut().poll(&mut cx4).is_pending());

            let fifth = crate::spawn_local(enclose! { (queue, started) async move {
                queue
                    .push_work(Controlled::immediate(5, Duration::from_secs(50), started))
                    .await
            }})
            .detach();
            yield_until(|| queue.queue.queue.borrow().len() == 5).await;

            drop(third);
            assert_eq!(wakes4.0.load(std::sync::atomic::Ordering::Relaxed), 1);
            drop(fourth);
            assert_eq!(queue.queue.queue.borrow().len(), 3);

            tx1.try_send(()).unwrap();
            tx2.try_send(()).unwrap();
            assert_eq!(first.await.unwrap().unwrap(), 1);
            assert_eq!(second.await.unwrap().unwrap(), 2);
            assert_eq!(fifth.await.unwrap().unwrap(), 5);
            assert_eq!(*started.borrow(), vec![1, 2, 5]);
            assert!(queue.queue.queue.borrow().is_empty());
        });
    }

    /// Design guard: cancelling a parked waiter in the middle of the FIFO send
    /// queue removes only its own entry and preserves order for surrounding
    /// callers.
    #[test]
    fn cancelling_a_parked_middle_waiter_preserves_order_and_queue() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<u32>::new(
                "middle-cancel",
                Duration::from_millis(250),
            ));
            let started = Rc::new(RefCell::new(Vec::new()));

            let (item1, tx1) = Controlled::gated(1, Duration::from_secs(10), started.clone());
            let first = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item1).await
            }})
            .detach();
            yield_until(|| started.borrow().as_slice() == [1]).await;

            let (item2, tx2) = Controlled::gated(2, Duration::from_secs(20), started.clone());
            let second = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item2).await
            }})
            .detach();
            yield_until(|| queue.sender.is_full()).await;

            let third = crate::spawn_local(enclose! { (queue, started) async move {
                queue
                    .push_work(Controlled::immediate(3, Duration::from_secs(30), started))
                    .await
            }})
            .detach();
            yield_until(|| queue.queue.queue.borrow().len() == 3).await;

            let mut fourth = Box::pin(queue.push_work(Controlled::immediate(
                4,
                Duration::from_secs(40),
                started.clone(),
            )));
            let wakes4 = std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let waker4 = std::task::Waker::from(wakes4);
            let mut cx4 = std::task::Context::from_waker(&waker4);
            assert!(fourth.as_mut().poll(&mut cx4).is_pending());

            let fifth = crate::spawn_local(enclose! { (queue, started) async move {
                queue
                    .push_work(Controlled::immediate(5, Duration::from_secs(50), started))
                    .await
            }})
            .detach();
            yield_until(|| queue.queue.queue.borrow().len() == 5).await;

            drop(fourth);
            assert_eq!(queue.queue.queue.borrow().len(), 4);

            tx1.try_send(()).unwrap();
            tx2.try_send(()).unwrap();
            assert_eq!(first.await.unwrap().unwrap(), 1);
            assert_eq!(second.await.unwrap().unwrap(), 2);
            assert_eq!(third.await.unwrap().unwrap(), 3);
            assert_eq!(fifth.await.unwrap().unwrap(), 5);
            assert_eq!(*started.borrow(), vec![1, 2, 3, 5]);
            assert!(queue.queue.queue.borrow().is_empty());
        });
    }

    /// Design guard: spuriously polling a parked send waiter with a new waker
    /// updates its waker without losing its FIFO position.
    #[test]
    fn spuriously_polling_a_parked_send_waiter_keeps_its_fifo_position() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<u32>::new(
                "spurious-poll",
                Duration::from_millis(250),
            ));
            let started = Rc::new(RefCell::new(Vec::new()));

            let (item1, tx1) = Controlled::gated(1, Duration::from_secs(10), started.clone());
            let first = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item1).await
            }})
            .detach();
            yield_until(|| started.borrow().as_slice() == [1]).await;

            let (item2, tx2) = Controlled::gated(2, Duration::from_secs(20), started.clone());
            let second = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item2).await
            }})
            .detach();
            yield_until(|| queue.sender.is_full()).await;

            let third = crate::spawn_local(enclose! { (queue, started) async move {
                queue
                    .push_work(Controlled::immediate(3, Duration::from_secs(30), started))
                    .await
            }})
            .detach();
            yield_until(|| queue.queue.queue.borrow().len() == 3).await;

            let mut fourth = Box::pin(queue.push_work(Controlled::immediate(
                4,
                Duration::from_secs(40),
                started.clone(),
            )));
            let wakes_old =
                std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let waker_old = std::task::Waker::from(wakes_old.clone());
            let mut cx_old = std::task::Context::from_waker(&waker_old);
            assert!(fourth.as_mut().poll(&mut cx_old).is_pending());

            let fifth = crate::spawn_local(enclose! { (queue, started) async move {
                queue
                    .push_work(Controlled::immediate(5, Duration::from_secs(50), started))
                    .await
            }})
            .detach();
            yield_until(|| queue.queue.queue.borrow().len() == 5).await;

            let wakes_new =
                std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let waker_new = std::task::Waker::from(wakes_new.clone());
            let mut cx_new = std::task::Context::from_waker(&waker_new);
            assert!(fourth.as_mut().poll(&mut cx_new).is_pending());

            tx1.try_send(()).unwrap();
            tx2.try_send(()).unwrap();
            yield_until(|| wakes_new.0.load(std::sync::atomic::Ordering::Relaxed) == 1).await;
            assert_eq!(wakes_old.0.load(std::sync::atomic::Ordering::Relaxed), 0);

            assert_eq!(first.await.unwrap().unwrap(), 1);
            assert_eq!(second.await.unwrap().unwrap(), 2);
            assert_eq!(third.await.unwrap().unwrap(), 3);
            assert_eq!(fourth.await.unwrap(), 4);
            assert_eq!(fifth.await.unwrap().unwrap(), 5);
            assert_eq!(*started.borrow(), vec![1, 2, 3, 4, 5]);
            assert!(queue.queue.queue.borrow().is_empty());
        });
    }

    /// Design guard: submitting the same `Rc` source multiple times tracks
    /// each admission by unique ID so cancelling one waiter withdraws only its
    /// own entry.
    #[test]
    fn duplicate_rc_sources_withdraw_only_the_cancelled_entry() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<u32>::new(
                "dup-rc",
                Duration::from_millis(250),
            ));
            let started = Rc::new(RefCell::new(Vec::new()));

            let (item1, tx1) = Controlled::gated(1, Duration::from_secs(10), started.clone());
            let first = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item1).await
            }})
            .detach();
            yield_until(|| started.borrow().as_slice() == [1]).await;

            let (item2, tx2) = Controlled::gated(2, Duration::from_secs(20), started.clone());
            let second = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item2).await
            }})
            .detach();
            yield_until(|| queue.sender.is_full()).await;

            let shared = Controlled::immediate(7, Duration::from_secs(30), started.clone());
            let mut third = Box::pin(queue.push_work(shared.clone()));
            let wakes3 = std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let waker3 = std::task::Waker::from(wakes3);
            let mut cx3 = std::task::Context::from_waker(&waker3);
            assert!(third.as_mut().poll(&mut cx3).is_pending());

            let fourth = crate::spawn_local(enclose! { (queue, shared) async move {
                queue.push_work(shared).await
            }})
            .detach();
            yield_until(|| queue.queue.queue.borrow().len() == 4).await;

            drop(third);
            assert_eq!(queue.queue.queue.borrow().len(), 3);

            tx1.try_send(()).unwrap();
            tx2.try_send(()).unwrap();
            assert_eq!(first.await.unwrap().unwrap(), 1);
            assert_eq!(second.await.unwrap().unwrap(), 2);
            assert_eq!(fourth.await.unwrap().unwrap(), 7);
            assert_eq!(*started.borrow(), vec![1, 2, 7]);
            assert!(queue.queue.queue.borrow().is_empty());
        });
    }

    /// Design guard: cancelling a caller after its item entered the bounded
    /// channel (while awaiting the reply) must neither withdraw the in-flight
    /// entry nor stall subsequent callers.
    #[test]
    fn cancelling_after_send_while_waiting_for_reply_does_not_block_next_caller() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<u32>::new(
                "cancel-after-send",
                Duration::from_millis(250),
            ));
            let started = Rc::new(RefCell::new(Vec::new()));

            let (item1, tx1) = Controlled::gated(1, Duration::from_secs(10), started.clone());
            let first = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item1).await
            }})
            .detach();
            yield_until(|| started.borrow().as_slice() == [1]).await;

            let mut second = Box::pin(queue.push_work(Controlled::immediate(
                2,
                Duration::from_secs(20),
                started.clone(),
            )));
            let wakes2 = std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let waker2 = std::task::Waker::from(wakes2);
            let mut cx2 = std::task::Context::from_waker(&waker2);
            assert!(second.as_mut().poll(&mut cx2).is_pending());
            assert!(queue.sender.is_full());

            let third = crate::spawn_local(enclose! { (queue, started) async move {
                queue
                    .push_work(Controlled::immediate(3, Duration::from_secs(30), started))
                    .await
            }})
            .detach();
            yield_until(|| queue.queue.queue.borrow().len() == 3).await;

            drop(second);
            assert_eq!(queue.queue.queue.borrow().len(), 3);

            tx1.try_send(()).unwrap();
            assert_eq!(first.await.unwrap().unwrap(), 1);
            assert_eq!(third.await.unwrap().unwrap(), 3);
            assert_eq!(*started.borrow(), vec![1, 2, 3]);
            assert!(queue.queue.queue.borrow().is_empty());
        });
    }

    #[test]
    fn an_item_due_at_once_raises_the_shares() {
        let queue = InnerQueue::<u32>::new(Duration::from_millis(250));
        queue.admit(Rc::new(Due(Duration::ZERO))).unwrap();
        let shares = queue.shares();
        assert!(shares > 900, "an item already due left shares at {shares}");
    }

    #[test]
    fn a_priority_bump_holds_while_another_is_dropped() {
        let queue = Rc::new(InnerQueue::<usize>::new(Duration::from_millis(250)));
        let ahead = DeadlineSourceTest::new(Duration::from_secs(1), 1000);
        ahead.processed_units.set(1000 * 1000);
        queue.admit(ahead).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        let first = PriorityBump::new(queue.clone());
        let second = PriorityBump::new(queue.clone());
        drop(first);
        assert_eq!(queue.shares(), 250);
        drop(second);
    }

    #[test]
    fn a_finished_item_does_not_hold_back_an_earlier_deadline() {
        test_executor!(async move {
            let queue = DeadlineQueue::<u32>::new("finished", Duration::from_millis(250));
            queue
                .push_work(Rc::new(Due(Duration::from_secs(60))))
                .await
                .unwrap();
            queue
                .push_work(Rc::new(Due(Duration::from_secs(1))))
                .await
                .expect("an empty queue refused an earlier deadline");
        });
    }

    #[test]
    fn a_dropped_queue_releases_its_task_queue() {
        test_executor!(async move {
            let queue = DeadlineQueue::<u32>::new("released", Duration::from_millis(250));
            queue
                .push_work(Rc::new(Due(Duration::from_secs(1))))
                .await
                .unwrap();
            let tq = queue.task_queue();
            let controller = Rc::downgrade(&queue.queue);
            drop(queue);
            for _ in 0..100 {
                if controller.upgrade().is_none() {
                    break;
                }
                crate::timer::sleep(Duration::from_millis(1)).await;
            }
            assert!(
                controller.upgrade().is_none(),
                "the controller outlived its queue"
            );
            assert!(crate::executor().task_queue_stats(tq).is_err());
        });
    }

    #[test]
    fn a_dropped_queue_finishes_the_action_in_flight() {
        test_executor!(async move {
            let queue = DeadlineQueue::<u32>::new("in flight", Duration::from_millis(250));
            let done = Rc::new(Cell::new(false));
            let abandoned = crate::timer::timeout(Duration::from_millis(5), async {
                Ok(queue.push_work(Rc::new(Finishes(done.clone()))).await)
            })
            .await;
            assert!(abandoned.is_err());
            let controller = Rc::downgrade(&queue.queue);
            drop(queue);
            for _ in 0..100 {
                if controller.upgrade().is_none() {
                    break;
                }
                crate::timer::sleep(Duration::from_millis(1)).await;
            }
            assert!(
                done.get(),
                "dropping the queue cancelled the action in flight"
            );
            assert!(
                controller.upgrade().is_none(),
                "the controller outlived its queue"
            );
        });
    }

    #[test]
    fn a_cancelled_push_does_not_take_the_next_answer() {
        test_executor!(async move {
            let queue: DeadlineQueue<u32> =
                DeadlineQueue::new("answers", Duration::from_millis(250));
            let cancelled = crate::timer::timeout(Duration::from_millis(5), async {
                Ok(queue
                    .push_work(Rc::new(Tagged(1, Duration::from_millis(20))))
                    .await)
            })
            .await;
            assert!(cancelled.is_err());
            let answer = queue
                .push_work(Rc::new(Tagged(2, Duration::from_millis(1))))
                .await
                .unwrap();
            assert_eq!(answer, 2);
        });
    }

    #[test]
    fn a_push_cancelled_before_it_was_sent_leaves_no_entry() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<u32>::new(
                "entries",
                Duration::from_millis(250),
            ));
            let slow = |id| Rc::new(Tagged(id, Duration::from_millis(30)));
            let first = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(slow(1)).await.unwrap()
            }})
            .detach();
            crate::executor().yield_task_queue_now().await;
            let second = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(slow(2)).await.unwrap()
            }})
            .detach();
            crate::executor().yield_task_queue_now().await;
            let blocked = crate::timer::timeout(Duration::from_millis(5), async {
                Ok(queue.push_work(slow(3)).await)
            })
            .await;
            assert!(blocked.is_err());
            assert_eq!(first.await, Some(1));
            assert_eq!(second.await, Some(2));
            assert!(queue.queue.queue.borrow().is_empty());
        });
    }
    use crate::{
        enclose,
        timer::{Timer, TimerActionRepeat},
    };

    struct DeadlineSourceTest {
        duration: Duration,
        total_units: usize,
        processed_units: Cell<usize>,
        drop_guarantee: Rc<Cell<bool>>,
    }

    impl DeadlineSourceTest {
        fn new(duration: Duration, total_units: usize) -> Rc<Self> {
            Rc::new(Self {
                duration,
                total_units,
                processed_units: Cell::new(0),
                drop_guarantee: Rc::new(Cell::new(false)),
            })
        }
        async fn wait(self: Rc<Self>) -> usize {
            Timer::new(self.duration).await;
            0
        }
    }

    impl Drop for DeadlineSourceTest {
        fn drop(&mut self) {
            self.drop_guarantee.set(true);
        }
    }

    impl DeadlineSource for DeadlineSourceTest {
        type Output = usize;

        fn expected_duration(&self) -> Duration {
            self.duration
        }

        fn action(self: Rc<Self>) -> Pin<Box<dyn Future<Output = Self::Output> + 'static>> {
            Box::pin(self.wait())
        }

        fn total_units(&self) -> u64 {
            self.total_units as _
        }

        fn processed_units(&self) -> u64 {
            self.processed_units.get() as _
        }
    }

    #[test]
    fn deadline_queue_does_not_accept_non_monotonic_durations() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::new("example", Duration::from_millis(1)));
            let tq = crate::spawn_local(enclose! { (queue) async move {
                let test = DeadlineSourceTest::new(Duration::from_secs(2_u64), 1);
                let res = queue.push_work(test).await.unwrap();
                assert_eq!(res, 0);
            }})
            .detach();

            Timer::new(Duration::from_millis(1)).await;
            let test = DeadlineSourceTest::new(Duration::from_secs(1_u64), 1);
            match queue.push_work(test).await {
                Err(x) => assert_eq!(x.kind(), io::ErrorKind::InvalidInput),
                Ok(_) => panic!("should have failed"),
            }
            tq.await;
        });
    }

    #[test]
    fn deadline_queue_behaves_well_with_zero_total_units() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<usize>::new(
                "example",
                Duration::from_millis(1),
            ));
            let test = DeadlineSourceTest::new(Duration::from_secs(1_u64), 0);
            let res = queue.push_work(test).await.unwrap();
            assert_eq!(res, 0);
        });
    }

    #[test]
    fn deadline_queue_successfully_drops_item_when_done() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<usize>::new(
                "example",
                Duration::from_millis(1),
            ));
            let test = DeadlineSourceTest::new(Duration::from_secs(1_u64), 0);
            let drop_happens = test.drop_guarantee.clone();
            let res = queue.push_work(test).await.unwrap();
            assert_eq!(res, 0);
            assert!(drop_happens.get());
        });
    }

    #[test]
    fn deadline_queue_behaves_well_if_we_process_too_much() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<usize>::new(
                "example",
                Duration::from_millis(1),
            ));
            let test = DeadlineSourceTest::new(Duration::from_secs(1_u64), 1000);
            let tq = crate::spawn_local(enclose! { (queue, test) async move {
                let res = queue.push_work(test).await.unwrap();
                assert_eq!(res, 0);
            }})
            .detach();

            Timer::new(Duration::from_millis(2)).await;
            test.processed_units.set(1000 * 1000);
            Timer::new(Duration::from_millis(2)).await;
            assert_eq!(queue.queue.shares(), 1);
            tq.await;
        });
    }

    #[test]
    fn deadline_queue_shares_increase_if_we_dont_process() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<usize>::new(
                "example",
                Duration::from_millis(1),
            ));
            let test = DeadlineSourceTest::new(Duration::from_secs(1_u64), 1000);
            let tq = crate::spawn_local(enclose! { (queue, test) async move {
                let res = queue.push_work(test).await.unwrap();
                assert_eq!(res, 0);
            }})
            .detach();

            Timer::new(Duration::from_millis(900)).await;
            assert!(queue.queue.shares() > 800);
            tq.await;
        });
    }

    #[test]
    fn deadline_queue_shares_ok_if_we_process_smoothly() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<usize>::new(
                "example",
                Duration::from_millis(10),
            ));
            let test = DeadlineSourceTest::new(Duration::from_secs(1_u64), 1000);
            let tq = crate::spawn_local(enclose! { (queue, test) async move {
                let res = queue.push_work(test).await.unwrap();
                assert_eq!(res, 0);
            }})
            .detach();

            let start = Instant::now();
            let last_shares = Rc::new(Cell::new(0));
            let action = TimerActionRepeat::repeat(move || {
                enclose! { (queue, test, last_shares) async move {
                    let elapsed = start.elapsed().as_millis();
                    let shares = queue.queue.shares();
                    let old = last_shares.replace(shares) as isize;
                    if elapsed > 500 && elapsed < 850 {
                        let diff = old - shares as isize;
                        assert!(diff.abs() < 200, "Found diff: {diff}");
                    }
                    if test.processed_units.replace(elapsed as usize) < 1000 {
                        Some(Duration::from_millis(50))
                    } else {
                        None
                    }
                }}
            });
            tq.await;
            action.join().await;
        });
    }

    #[test]
    fn deadline_queue_second_queued_item_increases_slope() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::new("example", Duration::from_millis(1)));
            let tq = crate::spawn_local(enclose! { (queue) async move {
                let test = DeadlineSourceTest::new(Duration::from_secs(1_u64), 1);
                let res = queue.push_work(test).await.unwrap();
                assert_eq!(res, 0);
            }})
            .detach();

            Timer::new(Duration::from_millis(2)).await;
            let shares_first = queue.queue.shares();
            let tq2 = crate::spawn_local(enclose! { (queue) async move {
                let test = DeadlineSourceTest::new(Duration::from_secs(1_u64), 1000);
                let res = queue.push_work(test).await.unwrap();
                assert_eq!(res, 0);
            }})
            .detach();

            Timer::new(Duration::from_millis(2)).await;
            let shares_second = queue.queue.shares();
            assert!(
                shares_second > shares_first,
                "the second element that we push should rush the first"
            );
            tq.await;
            tq2.await;
        });
    }

    /// Regression test: if B's `Waker::clone` reentrantly calls `push_work` for
    /// C while the send gate is locked, B must still retain its earlier FIFO
    /// send-turn position ahead of C so actions execute in admission order.
    #[test]
    fn push_work_preserves_admission_order_across_reentrant_waker_clone() {
        test_executor!(async move {
            let queue = Rc::new(DeadlineQueue::<u32>::new(
                "fifo-reentrant-clone",
                Duration::from_millis(250),
            ));
            let started = Rc::new(RefCell::new(Vec::new()));

            let (item1, tx1) = Controlled::gated(1, Duration::from_secs(10), started.clone());
            let first = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item1).await
            }})
            .detach();
            yield_until(|| started.borrow().as_slice() == [1]).await;

            let (item2, tx2) = Controlled::gated(2, Duration::from_secs(20), started.clone());
            let second = crate::spawn_local(enclose! { (queue) async move {
                queue.push_work(item2).await
            }})
            .detach();
            yield_until(|| queue.sender.is_full()).await;

            let item_a = Controlled::immediate(3, Duration::from_secs(30), started.clone());
            let qa = queue.clone();
            let mut fut_a = Box::pin(async move { qa.push_work(item_a).await });
            let wakes_a = std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let waker_a = std::task::Waker::from(wakes_a.clone());
            let mut cx_a = std::task::Context::from_waker(&waker_a);
            assert!(fut_a.as_mut().poll(&mut cx_a).is_pending());

            let item_b = Controlled::immediate(4, Duration::from_secs(40), started.clone());
            let qb = queue.clone();
            let mut fut_b = Box::pin(async move { qb.push_work(item_b).await });

            type PushFut = Pin<Box<dyn Future<Output = io::Result<u32>>>>;

            std::thread_local! {
                static ON_CLONE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
            }

            /// Clones the thread-safe `Arc<WakeCounter>` waker data and runs
            /// the scoped thread-local reentrant clone hook once on the test
            /// thread. If the hook panics after incrementing the strong count,
            /// that extra count leaks harmlessly without risking use-after-free.
            ///
            /// # Safety
            /// `ptr` must originate from `Arc::into_raw` for `WakeCounter` and
            /// remain valid while any cloned `RawWaker` is live.
            unsafe fn raw_clone(ptr: *const ()) -> std::task::RawWaker {
                let counter = ptr as *const WakeCounter;
                std::sync::Arc::increment_strong_count(counter);
                let hook = ON_CLONE
                    .try_with(|slot| slot.borrow_mut().take())
                    .ok()
                    .flatten();
                if let Some(hook) = hook {
                    hook();
                }
                std::task::RawWaker::new(ptr, &VTABLE)
            }

            /// Consumes one `Arc<WakeCounter>` reference and records a wake.
            ///
            /// # Safety
            /// `ptr` must transfer ownership of one strong `Arc<WakeCounter>`
            /// reference created by `Arc::into_raw` or `raw_clone`.
            unsafe fn raw_wake(ptr: *const ()) {
                let counter = std::sync::Arc::from_raw(ptr as *const WakeCounter);
                counter.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }

            /// Records a wake without consuming the `Arc<WakeCounter>` reference.
            ///
            /// # Safety
            /// `ptr` must point to a live `WakeCounter` managed by `Arc`.
            unsafe fn raw_wake_by_ref(ptr: *const ()) {
                let counter = &*(ptr as *const WakeCounter);
                counter.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }

            /// Releases one `Arc<WakeCounter>` reference on waker drop.
            ///
            /// # Safety
            /// `ptr` must transfer ownership of one strong `Arc<WakeCounter>`
            /// reference created by `Arc::into_raw` or `raw_clone`.
            unsafe fn raw_drop(ptr: *const ()) {
                drop(std::sync::Arc::from_raw(ptr as *const WakeCounter));
            }

            static VTABLE: std::task::RawWakerVTable =
                std::task::RawWakerVTable::new(raw_clone, raw_wake, raw_wake_by_ref, raw_drop);

            /// Builds a thread-safe `Waker` backed by `Arc<WakeCounter>` whose
            /// `clone` triggers the scoped thread-local `ON_CLONE` hook.
            ///
            /// # Safety
            /// `VTABLE` satisfies `RawWakerVTable`'s thread-safety and
            /// reference-counting contracts via `Arc<WakeCounter>` and
            /// `thread_local!`.
            fn make_waker(counter: std::sync::Arc<WakeCounter>) -> std::task::Waker {
                unsafe {
                    std::task::Waker::from_raw(std::task::RawWaker::new(
                        std::sync::Arc::into_raw(counter).cast(),
                        &VTABLE,
                    ))
                }
            }

            let _clear = scopeguard::guard((), |()| {
                let _ = ON_CLONE.try_with(|slot| slot.borrow_mut().take());
            });

            let wakes_b = std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let wakes_c = std::sync::Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
            let fut_c_slot: Rc<RefCell<Option<PushFut>>> = Rc::new(RefCell::new(None));
            {
                let q = queue.clone();
                let started_c = started.clone();
                let slot_c = fut_c_slot.clone();
                let wakes_c = wakes_c.clone();
                ON_CLONE.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move || {
                        let item_c = Controlled::immediate(5, Duration::from_secs(50), started_c);
                        let mut fut_c: PushFut = Box::pin(async move { q.push_work(item_c).await });
                        let waker_c = std::task::Waker::from(wakes_c);
                        let mut cx_c = std::task::Context::from_waker(&waker_c);
                        assert!(fut_c.as_mut().poll(&mut cx_c).is_pending());
                        *slot_c.borrow_mut() = Some(fut_c);
                    }));
                });
            }
            let waker_b = make_waker(wakes_b.clone());
            let mut cx_b = std::task::Context::from_waker(&waker_b);
            assert!(fut_b.as_mut().poll(&mut cx_b).is_pending());
            let fut_c = fut_c_slot
                .borrow_mut()
                .take()
                .expect("B's Waker::clone must have polled C");

            tx1.try_send(()).unwrap();
            tx2.try_send(()).unwrap();
            assert_eq!(first.await.unwrap().unwrap(), 1);
            assert_eq!(second.await.unwrap().unwrap(), 2);

            let task_a = crate::spawn_local(async move { fut_a.await.unwrap() }).detach();
            let task_b = crate::spawn_local(async move { fut_b.await.unwrap() }).detach();
            let task_c = crate::spawn_local(async move { fut_c.await.unwrap() }).detach();

            assert_eq!(task_a.await.unwrap(), 3);
            assert_eq!(task_b.await.unwrap(), 4);
            assert_eq!(task_c.await.unwrap(), 5);
            assert_eq!(
                *started.borrow(),
                vec![1, 2, 3, 4, 5],
                "items must execute in strict FIFO admission order"
            );
        });
    }
}

#[cfg(test)]
mod auto_traits {
    fn unpin<T: Unpin>() {}

    /// The public API snapshot lists `DeadlineQueue<T>` as `!Unpin` since
    /// the reply channel went into the request: rustdoc synthesises auto
    /// trait impls heuristically and gives up on a channel type nested in
    /// another's parameter. The compiler does not, and this is what it says.
    #[test]
    fn deadline_queue_is_unpin() {
        unpin::<super::DeadlineQueue<u32>>();
    }
}
