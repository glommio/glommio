//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! OS-agnostic unit and Miri tests for `CoreExecutor<B>` driven by a pure-Rust
//! mock backend with deterministic `NanosInstant` time.

use alloc::{
    collections::VecDeque,
    rc::{Rc, Weak},
    string::String,
    vec::Vec,
};
use core::{
    cell::{Cell, RefCell},
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
    time::Duration,
};
use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::{
    error::QueueErrorKind,
    executor::{
        CoreContext, CoreExecutor, ExecutorBackend, ExecutorId, Latency, LocalContextSlot,
        TaskQueueHandle, WeakExecutorBackend,
    },
    task::{DefaultHooks, ForeignWake},
    time::{Clock, NanosInstant},
    Shares, SharesManager,
};

#[derive(Debug, Default)]
struct MockClock {
    now_ns: Cell<u64>,
    panic_on_now: Cell<bool>,
}

impl MockClock {
    fn advance(&self, delta: Duration) {
        let add = u64::try_from(delta.as_nanos()).unwrap_or(u64::MAX);
        self.now_ns.set(self.now_ns.get().saturating_add(add));
    }
}

impl Clock for MockClock {
    type Instant = NanosInstant;

    fn now(&self) -> Self::Instant {
        if self.panic_on_now.replace(false) {
            panic!("mock clock panic");
        }
        NanosInstant::from_nanos(self.now_ns.get())
    }
}

#[derive(Debug)]
struct MockState {
    clock: MockClock,
    preempt: Cell<bool>,
    latency_queues_exist: Cell<bool>,
    query_stats_on_latency_notify: Cell<bool>,
    panic_on_enter_queue: Cell<bool>,
    restore_queue_calls: Cell<usize>,
    tightened_latency: Cell<Option<Duration>>,
    active_queue_ctx: Cell<(TaskQueueHandle, Latency)>,
    pending_wakes: RefCell<VecDeque<Waker>>,
    react_calls: Cell<usize>,
    park_calls: Cell<usize>,
    shutdown_called: Cell<bool>,
    slice_entries: RefCell<Vec<(TaskQueueHandle, String)>>,
    slice_exits: Cell<usize>,
    enable_slice_guard: Cell<bool>,
}

#[derive(Debug, Clone)]
struct MockBackend {
    state: Rc<MockState>,
}

impl MockBackend {
    fn new() -> Self {
        Self {
            state: Rc::new(MockState {
                clock: MockClock::default(),
                preempt: Cell::new(false),
                latency_queues_exist: Cell::new(false),
                query_stats_on_latency_notify: Cell::new(false),
                panic_on_enter_queue: Cell::new(false),
                restore_queue_calls: Cell::new(0),
                tightened_latency: Cell::new(None),
                active_queue_ctx: Cell::new((TaskQueueHandle::default(), Latency::NotImportant)),
                pending_wakes: RefCell::new(VecDeque::new()),
                react_calls: Cell::new(0),
                park_calls: Cell::new(0),
                shutdown_called: Cell::new(false),
                slice_entries: RefCell::new(Vec::new()),
                slice_exits: Cell::new(0),
                enable_slice_guard: Cell::new(false),
            }),
        }
    }
}

#[derive(Debug, Default)]
struct WeakMockBackend {
    state: Weak<MockState>,
}

impl WeakExecutorBackend<MockBackend> for WeakMockBackend {
    fn upgrade(&self) -> Option<MockBackend> {
        self.state.upgrade().map(|state| MockBackend { state })
    }
}

std::thread_local! {
    static MOCK_SLOT: Cell<*const CoreContext<MockBackend>> = const { Cell::new(core::ptr::null()) };
}

struct MockSlot;

/// # Safety
/// Backed by a `std::thread_local!` `Cell`, so reads and swaps are strictly
/// thread-local, start as null, restore the prior pointer, and never reenter
/// executor or task operations.
unsafe impl LocalContextSlot<MockBackend> for MockSlot {
    #[inline(always)]
    fn current_ptr() -> *const CoreContext<MockBackend> {
        MOCK_SLOT.with(Cell::get)
    }

    #[inline(always)]
    unsafe fn swap_current_ptr(
        next: *const CoreContext<MockBackend>,
    ) -> *const CoreContext<MockBackend> {
        MOCK_SLOT.with(|slot| slot.replace(next))
    }
}

struct MockWake;

/// # Safety
/// `current_executor_id` reads `CoreContext::<MockBackend>::current_id()` from
/// the thread-local `MockSlot` without reentering any task operations; these
/// single-threaded tests never deliver foreign wakes across threads.
unsafe impl ForeignWake for MockWake {
    fn current_executor_id() -> Option<usize> {
        CoreContext::<MockBackend>::current_id()
    }

    fn queue_foreign_wake(
        _executor_id: usize,
        _latency_matters: bool,
        _make_waker: impl FnOnce() -> Waker,
    ) {
    }
}

struct MockSliceGuard {
    state: Rc<MockState>,
}

impl Drop for MockSliceGuard {
    fn drop(&mut self) {
        self.state.slice_exits.set(self.state.slice_exits.get() + 1);
    }
}

impl ExecutorBackend for MockBackend {
    type Clock = MockClock;
    type Slot = MockSlot;
    type TaskHooks = DefaultHooks<MockWake>;
    type Weak = WeakMockBackend;
    type Error = ();
    type QueueContext = (TaskQueueHandle, Latency);
    type SliceGuard = MockSliceGuard;

    fn clock(&self) -> &Self::Clock {
        &self.state.clock
    }

    fn downgrade(&self) -> Self::Weak {
        WeakMockBackend {
            state: Rc::downgrade(&self.state),
        }
    }

    fn need_preempt(&self) -> bool {
        self.state.preempt.get()
    }

    fn react(
        &self,
        _timeout: impl Fn() -> Option<Duration>,
        may_sleep: bool,
    ) -> Result<bool, Self::Error> {
        self.state.react_calls.set(self.state.react_calls.get() + 1);
        if may_sleep {
            self.state.park_calls.set(self.state.park_calls.get() + 1);
        }
        let wakers: Vec<Waker> = self.state.pending_wakes.borrow_mut().drain(..).collect();
        let woke = !wakers.is_empty();
        for waker in wakers {
            waker.wake();
        }
        self.state.preempt.set(false);
        self.state.clock.advance(Duration::from_micros(10));
        Ok(woke)
    }

    fn inform_latency_queues(&self, exist: bool) {
        self.state.latency_queues_exist.set(exist);
        if self.state.query_stats_on_latency_notify.get() {
            CoreContext::<MockBackend>::try_with_current(|ctx| {
                let _ = ctx.executor_stats();
            });
        }
    }

    fn tighten_preempt_timer(&self, latency: Duration) {
        self.state.tightened_latency.set(Some(latency));
    }

    fn enter_queue(&self, handle: TaskQueueHandle, latency: Latency) -> Self::QueueContext {
        if self.state.panic_on_enter_queue.replace(false) {
            panic!("mock enter_queue panic");
        }
        self.state.active_queue_ctx.replace((handle, latency))
    }

    fn restore_queue(&self, prev: Self::QueueContext) {
        self.state
            .restore_queue_calls
            .set(self.state.restore_queue_calls.get() + 1);
        self.state.active_queue_ctx.set(prev);
    }

    fn wants_slice_guard(&self) -> bool {
        self.state.enable_slice_guard.get()
    }

    fn enter_slice(
        &self,
        handle: TaskQueueHandle,
        name: String,
        _start: NanosInstant,
        _preempt_duration: Duration,
    ) -> Option<Self::SliceGuard> {
        self.state.slice_entries.borrow_mut().push((handle, name));
        Some(MockSliceGuard {
            state: Rc::clone(&self.state),
        })
    }

    fn on_shutdown(&self) {
        self.state.shutdown_called.set(true);
    }
}

struct YieldOnce(bool);

impl Future for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

#[test]
fn core_executor_runs_spawned_tasks_and_tracks_stats() {
    let backend = MockBackend::new();
    backend.state.enable_slice_guard.set(true);
    let state = Rc::clone(&backend.state);
    let ex = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(10),
        None,
        backend,
    );

    let pre_spawned = ex.spawn(async { 10usize });
    let out = ex.run(async {
        let t = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.spawn_internal(async {
                YieldOnce(false).await;
                32usize
            })
        });
        pre_spawned.await + t.await
    });

    assert_eq!(out, 42);
    assert!(ex.context().executor_stats().tasks_executed() >= 2);
    assert!(!state.slice_entries.borrow().is_empty());
    assert_eq!(state.slice_entries.borrow().len(), state.slice_exits.get());

    drop(ex);
    assert!(state.shutdown_called.get());
    assert!(!CoreContext::<MockBackend>::is_slot_set());
}

#[test]
fn core_executor_manages_task_queues_and_latency_notifications() {
    let backend = MockBackend::new();
    let state = Rc::clone(&backend.state);
    let ex = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(100),
        None,
        backend,
    );

    assert_eq!(
        ex.remove_task_queue(TaskQueueHandle::default()),
        Err(QueueErrorKind::StillActive)
    );
    assert_eq!(
        ex.remove_task_queue(TaskQueueHandle::from_index(999)),
        Err(QueueErrorKind::NotFound)
    );

    let hi = ex.create_task_queue(
        Shares::Static(1000),
        Latency::Matters(Duration::from_millis(2)),
        "latency",
    );
    assert!(state.latency_queues_exist.get());
    assert_eq!(
        state.tightened_latency.get(),
        Some(Duration::from_millis(2))
    );

    let res = ex.run(async {
        let task = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.spawn_into(
                async { CoreContext::<MockBackend>::with_current(|c| c.current_task_queue()) },
                hi,
            )
            .unwrap()
        });
        task.await
    });
    assert_eq!(res, hi);

    assert_eq!(ex.remove_task_queue(hi), Ok(()));
    assert!(!state.latency_queues_exist.get());
    assert_eq!(
        ex.spawn_into(async {}, hi).err(),
        Some(QueueErrorKind::NotFound)
    );
}

#[test]
fn core_executor_unwinds_non_static_root_future_and_output_with_cleanup_context() {
    struct BorrowGuard<'a> {
        data: &'a str,
        observed_queue: &'a Cell<Option<TaskQueueHandle>>,
        dropped: &'a Cell<bool>,
    }

    impl Drop for BorrowGuard<'_> {
        fn drop(&mut self) {
            assert_eq!(self.data, "core-borrowed");
            let q = CoreContext::<MockBackend>::with_current(|ctx| ctx.current_task_queue());
            self.observed_queue.set(Some(q));
            self.dropped.set(true);
        }
    }

    let backend = MockBackend::new();
    let ex = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(100),
        None,
        backend,
    );

    {
        let local = String::from("core-borrowed");
        let observed = Cell::new(None);
        let dropped = Cell::new(false);
        let res = catch_unwind(AssertUnwindSafe(|| {
            ex.run(async {
                let _guard = BorrowGuard {
                    data: &local,
                    observed_queue: &observed,
                    dropped: &dropped,
                };
                CoreContext::<MockBackend>::with_current(|ctx| {
                    ctx.spawn_into(
                        async {
                            panic!("sibling panic in core executor");
                        },
                        TaskQueueHandle::default(),
                    )
                    .unwrap()
                    .detach();
                });
                core::future::pending::<()>().await;
            });
        }));
        assert!(res.is_err());
        assert!(dropped.get());
        assert_eq!(observed.get(), Some(TaskQueueHandle::default()));
    }

    {
        let local = String::from("core-borrowed");
        let observed = Cell::new(None);
        let dropped = Cell::new(false);
        let res = catch_unwind(AssertUnwindSafe(|| {
            let _out = ex.run(async {
                CoreContext::<MockBackend>::with_current(|ctx| {
                    ctx.spawn_into(
                        async {
                            panic!("sibling panic after root output ready");
                        },
                        TaskQueueHandle::default(),
                    )
                    .unwrap()
                    .detach();
                });
                BorrowGuard {
                    data: &local,
                    observed_queue: &observed,
                    dropped: &dropped,
                }
            });
        }));
        assert!(res.is_err());
        assert!(dropped.get());
        assert_eq!(observed.get(), Some(TaskQueueHandle::default()));
    }

    assert_eq!(ex.run(async { 77usize }), 77);
}

#[test]
fn core_executor_rejects_nested_run_and_restores_slot_on_unwind() {
    let outer = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(10),
        None,
        MockBackend::new(),
    );
    let inner = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(10),
        None,
        MockBackend::new(),
    );
    let outer_id = outer.id();

    outer.run(async {
        let res = catch_unwind(AssertUnwindSafe(|| inner.run(async {})));
        assert!(res.is_err());
        assert_eq!(CoreContext::<MockBackend>::current_id(), Some(outer_id));
    });
    assert_eq!(CoreContext::<MockBackend>::current_id(), None);
}

#[test]
fn inform_latency_queues_runs_without_holding_queue_borrow() {
    let backend = MockBackend::new();
    backend.state.query_stats_on_latency_notify.set(true);
    let ex = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(100),
        None,
        backend,
    );

    ex.run(async {
        let tq = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.create_task_queue(
                Shares::Static(1000),
                Latency::Matters(Duration::from_millis(5)),
                "lat",
            )
        });
        CoreContext::<MockBackend>::with_current(|ctx| ctx.remove_task_queue(tq)).unwrap();
    });
}

#[test]
fn initial_shares_adjustment_interval_starts_after_first_sample() {
    struct SlowShares {
        state: Rc<MockState>,
        calls: Cell<usize>,
    }

    impl SharesManager for SlowShares {
        fn shares(&self) -> usize {
            self.calls.set(self.calls.get() + 1);
            self.state.clock.advance(Duration::from_millis(300));
            500
        }

        fn adjustment_period(&self) -> Duration {
            Duration::from_millis(250)
        }
    }

    let backend = MockBackend::new();
    let shares = Rc::new(SlowShares {
        state: Rc::clone(&backend.state),
        calls: Cell::new(0),
    });
    let ex = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(100),
        None,
        backend,
    );
    let tq = ex.create_task_queue(
        Shares::Dynamic(shares.clone()),
        Latency::NotImportant,
        "slow",
    );
    assert_eq!(shares.calls.get(), 1);

    let out = ex.run(async {
        CoreContext::<MockBackend>::with_current(|ctx| ctx.spawn_into(async { 7usize }, tq))
            .unwrap()
            .await
    });
    assert_eq!(out, 7);
    assert_eq!(
        shares.calls.get(),
        1,
        "initial shares weight must hold for the full adjustment period after sampling"
    );
}

#[test]
fn enter_queue_panic_in_with_cleanup_restores_scheduler_state() {
    let backend = MockBackend::new();
    let state = Rc::clone(&backend.state);
    let ex = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(100),
        None,
        backend,
    );

    state.panic_on_enter_queue.set(true);
    let res = catch_unwind(AssertUnwindSafe(|| {
        ex.context().with_cleanup(None, || {});
    }));
    assert!(res.is_err());
    assert_eq!(state.restore_queue_calls.get(), 0);
    assert!(ex.context().queues().borrow().active_executing.is_none());
    assert_eq!(ex.run(async { 9usize }), 9);
}

#[test]
fn clock_panic_in_run_one_task_queue_leaves_queue_schedulable() {
    let backend = MockBackend::new();
    let state = Rc::clone(&backend.state);
    let ex = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(100),
        None,
        backend,
    );

    let pending_task = ex
        .spawn_into(async { 42usize }, TaskQueueHandle::default())
        .unwrap();
    state.clock.panic_on_now.set(true);
    let res = catch_unwind(AssertUnwindSafe(|| {
        ex.context().enter(|| {
            let _ = crate::executor::internal::executor_run_task_queues_idle(&ex);
        });
    }));
    assert!(res.is_err());
    {
        let queues = ex.context().queues().borrow();
        assert!(!queues.in_slice);
        assert!(queues.active_executing.is_none());
        assert_eq!(queues.active_executors.len(), 1);
    }
    assert_eq!(ex.run(pending_task), 42);
}

/// Regression test for #123: `remove_task_queue` must refuse with
/// `QueueErrorKind::StillActive` while any task owned by the queue is still
/// live (runnable, parked, detached, or pending cancellation cleanup), and
/// succeed once every live task completes, panics, or finishes cleanup,
/// without being blocked by an unread `JoinHandle` or a cloned `Scheduler`.
#[test]
fn remove_task_queue_refuses_live_parked_and_detached_tasks_until_done() {
    use core::{
        future::poll_fn,
        task::{Poll, Waker},
    };

    let backend = MockBackend::new();
    let clock = Rc::clone(&backend.state);
    let ex = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(100),
        None,
        backend,
    );

    ex.run(async {
        let tq = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.create_task_queue(Shares::Static(1000), Latency::NotImportant, "victim")
        });

        let waker: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));
        let ready = Rc::new(Cell::new(false));
        let waker_clone = Rc::clone(&waker);
        let ready_clone = Rc::clone(&ready);

        let handle = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.spawn_into(
                async move {
                    poll_fn(|cx| {
                        if ready_clone.get() {
                            Poll::Ready(())
                        } else {
                            *waker_clone.borrow_mut() = Some(cx.waker().clone());
                            Poll::Pending
                        }
                    })
                    .await;
                    42usize
                },
                tq,
            )
            .unwrap()
            .detach()
        });

        while waker.borrow().is_none() {
            yield_once(&clock).await;
        }

        CoreContext::<MockBackend>::with_current(|ctx| {
            assert_eq!(ctx.remove_task_queue(tq), Err(QueueErrorKind::StillActive));
        });

        ready.set(true);
        waker.borrow_mut().take().unwrap().wake();
        while !handle.is_finished() {
            yield_once(&clock).await;
        }

        CoreContext::<MockBackend>::with_current(|ctx| {
            assert_eq!(ctx.remove_task_queue(tq), Ok(()));
        });
        assert_eq!(handle.await, Some(42));

        let tq_detached = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.create_task_queue(Shares::Static(1000), Latency::NotImportant, "detached")
        });
        let waker2: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));
        let waker2_clone = Rc::clone(&waker2);
        let finished2 = Rc::new(Cell::new(false));
        let finished2_clone = Rc::clone(&finished2);
        CoreContext::<MockBackend>::with_current(|ctx| {
            let task = ctx
                .spawn_into(
                    async move {
                        poll_fn(|cx| {
                            if waker2_clone.borrow().is_some() {
                                Poll::Ready(())
                            } else {
                                *waker2_clone.borrow_mut() = Some(cx.waker().clone());
                                Poll::Pending
                            }
                        })
                        .await;
                        finished2_clone.set(true);
                    },
                    tq_detached,
                )
                .unwrap();
            drop(task.detach());
        });
        while waker2.borrow().is_none() {
            yield_once(&clock).await;
        }
        CoreContext::<MockBackend>::with_current(|ctx| {
            assert_eq!(
                ctx.remove_task_queue(tq_detached),
                Err(QueueErrorKind::StillActive)
            );
        });
        waker2.borrow().as_ref().unwrap().wake_by_ref();
        while !finished2.get() {
            yield_once(&clock).await;
        }
        drop(waker2.borrow_mut().take());
        CoreContext::<MockBackend>::with_current(|ctx| {
            assert_eq!(ctx.remove_task_queue(tq_detached), Ok(()));
        });

        let tq_abandoned = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.create_task_queue(Shares::Static(1000), Latency::NotImportant, "abandoned")
        });
        let waker3: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));
        let waker3_clone = Rc::clone(&waker3);
        CoreContext::<MockBackend>::with_current(|ctx| {
            let task = ctx
                .spawn_into(
                    async move {
                        poll_fn(|cx| {
                            *waker3_clone.borrow_mut() = Some(cx.waker().clone());
                            Poll::<()>::Pending
                        })
                        .await;
                    },
                    tq_abandoned,
                )
                .unwrap();
            drop(task.detach());
        });
        while waker3.borrow().is_none() {
            yield_once(&clock).await;
        }
        CoreContext::<MockBackend>::with_current(|ctx| {
            assert_eq!(
                ctx.remove_task_queue(tq_abandoned),
                Err(QueueErrorKind::StillActive)
            );
        });
        drop(waker3.borrow_mut().take());
        yield_once(&clock).await;
        yield_once(&clock).await;
        CoreContext::<MockBackend>::with_current(|ctx| {
            assert_eq!(ctx.remove_task_queue(tq_abandoned), Ok(()));
        });

        let tq_cancel = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.create_task_queue(Shares::Static(1000), Latency::NotImportant, "cancel")
        });
        let parked = Rc::new(Cell::new(false));
        let parked_clone = Rc::clone(&parked);
        let cancel_task = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.spawn_into(
                async move {
                    parked_clone.set(true);
                    core::future::pending::<()>().await;
                },
                tq_cancel,
            )
            .unwrap()
        });
        while !parked.get() {
            yield_once(&clock).await;
        }
        CoreContext::<MockBackend>::with_current(|ctx| {
            assert_eq!(
                ctx.remove_task_queue(tq_cancel),
                Err(QueueErrorKind::StillActive)
            );
        });
        assert_eq!(cancel_task.cancel().await, None);
        CoreContext::<MockBackend>::with_current(|ctx| {
            assert_eq!(ctx.remove_task_queue(tq_cancel), Ok(()));
        });

        let tq_sched = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.create_task_queue(Shares::Static(1000), Latency::NotImportant, "sched")
        });
        let _cloned_scheduler = CoreContext::<MockBackend>::with_current(|ctx| {
            ctx.get_queue(&tq_sched).unwrap().borrow().scheduler()
        });
        CoreContext::<MockBackend>::with_current(|ctx| {
            assert_eq!(ctx.remove_task_queue(tq_sched), Ok(()));
        });
    });
}

async fn yield_once(state: &MockState) {
    let mut yielded = false;
    core::future::poll_fn(|cx| {
        if yielded {
            core::task::Poll::Ready(())
        } else {
            yielded = true;
            state.clock.advance(Duration::from_micros(1));
            CoreContext::<MockBackend>::with_current(CoreContext::mark_me_for_yield);
            cx.waker().wake_by_ref();
            core::task::Poll::Pending
        }
    })
    .await;
}
