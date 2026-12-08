//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Deterministic unit and Miri tests for [`CoreReactor`], [`ReactorDriver`],
//! [`Timer`], [`sleep`], and [`timeout`] backed by a simulated `NanosInstant`
//! clock.

use alloc::{
    rc::{Rc, Weak},
    sync::Arc,
    vec::Vec,
};
use core::{
    cell::{Cell, RefCell},
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
    time::Duration,
};
use std::task::Wake;

use crate::{
    error::TimedOut,
    executor::{
        CoreContext, CoreExecutor, ExecutorBackend, ExecutorId, Latency, LocalContextSlot,
        TaskQueueHandle, WeakExecutorBackend,
    },
    reactor::{CoreReactor, ReactorDriver},
    task::{DefaultHooks, ForeignWake},
    time::{Clock, MonotonicInstant, NanosInstant},
    timer::{sleep, timeout, Timer},
};

#[derive(Debug, Clone)]
struct SimClock {
    now_ns: Rc<Cell<u64>>,
    reads: Rc<Cell<usize>>,
}

impl SimClock {
    fn new(start_ns: u64) -> Self {
        Self {
            now_ns: Rc::new(Cell::new(start_ns)),
            reads: Rc::new(Cell::new(0)),
        }
    }

    fn advance(&self, delta: Duration) {
        let add = u64::try_from(delta.as_nanos()).unwrap_or(u64::MAX);
        self.now_ns.set(self.now_ns.get().saturating_add(add));
    }

    fn reads(&self) -> usize {
        self.reads.get()
    }
}

impl Clock for SimClock {
    type Instant = NanosInstant;

    fn now(&self) -> Self::Instant {
        self.reads.set(self.reads.get() + 1);
        NanosInstant::from_nanos(self.now_ns.get())
    }
}

struct SimDriverState {
    clock: SimClock,
    preempt: Cell<bool>,
    slice_latency_sensitive: Cell<Option<bool>>,
    begin_pass_calls: Cell<usize>,
    wait_calls: Cell<usize>,
    park_calls: Cell<usize>,
    hastened_deadlines: RefCell<Vec<NanosInstant>>,
    latency_fired_once: Cell<bool>,
    latency_deferred_once: Cell<bool>,
    wait_events: Arc<std::sync::Mutex<Vec<&'static str>>>,
    on_wait: RefCell<Option<alloc::boxed::Box<dyn FnOnce()>>>,
}

#[derive(Clone)]
struct SimDriver {
    state: Rc<SimDriverState>,
}

impl SimDriver {
    fn new() -> Self {
        Self {
            state: Rc::new(SimDriverState {
                clock: SimClock::new(1_000_000),
                preempt: Cell::new(false),
                slice_latency_sensitive: Cell::new(None),
                begin_pass_calls: Cell::new(0),
                wait_calls: Cell::new(0),
                park_calls: Cell::new(0),
                hastened_deadlines: RefCell::new(Vec::new()),
                latency_fired_once: Cell::new(false),
                latency_deferred_once: Cell::new(false),
                wait_events: Arc::new(std::sync::Mutex::new(Vec::new())),
                on_wait: RefCell::new(None),
            }),
        }
    }
}

impl ReactorDriver for SimDriver {
    type Clock = SimClock;
    type Error = ();

    fn clock(&self) -> &Self::Clock {
        &self.state.clock
    }

    fn need_preempt(&self) -> bool {
        self.state.preempt.get()
    }

    fn current_slice_is_latency_sensitive(&self) -> Option<bool> {
        self.state.slice_latency_sensitive.get()
    }

    fn begin_pass(&self) {
        self.state
            .begin_pass_calls
            .set(self.state.begin_pass_calls.get() + 1);
    }

    fn wait(
        &self,
        _preempt_timer: impl Fn() -> Option<Duration>,
        next_user_timer: impl FnOnce() -> Option<Duration>,
        _latency_timer: Option<(NanosInstant, Duration)>,
        may_sleep: bool,
        _recheck_throttles: bool,
        woke: usize,
    ) -> Result<bool, Self::Error> {
        self.state.wait_calls.set(self.state.wait_calls.get() + 1);
        self.state.wait_events.lock().unwrap().push("wait");
        if may_sleep && woke == 0 {
            if let Some(delay) = next_user_timer() {
                self.state.park_calls.set(self.state.park_calls.get() + 1);
                self.state.clock.advance(delay);
                if let Some(hook) = self.state.on_wait.borrow_mut().take() {
                    hook();
                }
                return Ok(true);
            }
        }
        if let Some(hook) = self.state.on_wait.borrow_mut().take() {
            hook();
        }
        Ok(false)
    }

    fn hasten_latency_timer(&self, deadline: NanosInstant) {
        self.state.hastened_deadlines.borrow_mut().push(deadline);
    }

    fn latency_timer_fired(&self) -> bool {
        self.state.latency_fired_once.replace(false)
    }

    fn take_deferred_latency_timer(&self) -> bool {
        self.state.latency_deferred_once.replace(false)
    }
}

struct RecordingWaker {
    label: &'static str,
    log: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl Wake for RecordingWaker {
    fn wake(self: Arc<Self>) {
        self.log.lock().unwrap().push(self.label);
    }
}

struct AtomicFlagWaker(std::sync::atomic::AtomicBool);

impl Wake for AtomicFlagWaker {
    fn wake(self: Arc<Self>) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

struct SimBackend {
    reactor: Rc<CoreReactor<SimDriver>>,
}

struct WeakSimBackend {
    reactor: Weak<CoreReactor<SimDriver>>,
}

impl WeakExecutorBackend<SimBackend> for WeakSimBackend {
    fn upgrade(&self) -> Option<SimBackend> {
        self.reactor.upgrade().map(|reactor| SimBackend { reactor })
    }
}

std::thread_local! {
    static SIM_SLOT: Cell<*const CoreContext<SimBackend>> = const { Cell::new(core::ptr::null()) };
}

struct SimSlot;

/// # Safety
/// Private `std::thread_local! Cell` typed exclusively for
/// `CoreContext<SimBackend>`.
#[allow(unsafe_code)]
unsafe impl LocalContextSlot<SimBackend> for SimSlot {
    fn current_ptr() -> *const CoreContext<SimBackend> {
        SIM_SLOT.with(Cell::get)
    }

    unsafe fn swap_current_ptr(
        next: *const CoreContext<SimBackend>,
    ) -> *const CoreContext<SimBackend> {
        SIM_SLOT.with(|slot| slot.replace(next))
    }
}

struct SimWake;

/// # Safety
/// Pure thread-local identity lookup via `CoreContext::<SimBackend>::current_id`.
#[allow(unsafe_code)]
unsafe impl ForeignWake for SimWake {
    fn current_executor_id() -> Option<usize> {
        CoreContext::<SimBackend>::current_id()
    }

    fn queue_foreign_wake(
        _executor_id: usize,
        _latency_matters: bool,
        _make_waker: impl FnOnce() -> Waker,
    ) {
    }
}

impl ExecutorBackend for SimBackend {
    type Clock = SimClock;
    type Slot = SimSlot;
    type TaskHooks = DefaultHooks<SimWake>;
    type Weak = WeakSimBackend;
    type Error = ();
    type QueueContext = ();
    type SliceGuard = ();

    fn clock(&self) -> &Self::Clock {
        self.reactor.clock()
    }

    fn downgrade(&self) -> Self::Weak {
        WeakSimBackend {
            reactor: Rc::downgrade(&self.reactor),
        }
    }

    fn need_preempt(&self) -> bool {
        self.reactor.need_preempt()
    }

    fn react(
        &self,
        timeout: impl Fn() -> Option<Duration>,
        may_sleep: bool,
    ) -> Result<bool, Self::Error> {
        self.reactor.react(timeout, may_sleep)
    }

    fn spin_poll(&self) -> Result<bool, Self::Error> {
        self.reactor.spin_poll()
    }

    fn inform_latency_queues(&self, exist: bool) {
        self.reactor.inform_latency_queues(exist);
    }

    fn tighten_preempt_timer(&self, latency: Duration) {
        self.reactor.tighten_preempt_timer(latency);
    }

    fn enter_queue(&self, _handle: TaskQueueHandle, _latency: Latency) -> Self::QueueContext {}

    fn restore_queue(&self, _prev: Self::QueueContext) {}
}

#[test]
fn core_executor_and_core_reactor_drive_sleep_and_timeout_deterministically() {
    let driver = SimDriver::new();
    let state = Rc::clone(&driver.state);
    let reactor = Rc::new(CoreReactor::new(driver));
    let ex = CoreExecutor::new(
        ExecutorId::allocate(),
        Duration::from_millis(100),
        None,
        SimBackend {
            reactor: Rc::clone(&reactor),
        },
    );

    let r = Rc::clone(&reactor);
    let (slept_elapsed, fast_val, timed_out_err, dropped_loser) = ex.run(async move {
        let t0 = r.clock().now();
        sleep(&r, Duration::from_millis(25)).await;
        let slept_elapsed = r.clock().now().saturating_duration_since(t0);

        let reads_before = r.clock().reads();
        let fast_val = timeout(&r, Duration::from_secs(10), async { 42usize })
            .await
            .unwrap();
        assert_eq!(
            r.clock().reads(),
            reads_before,
            "immediately ready future in timeout must not read clock or arm a timer"
        );

        struct DropFlag(Rc<Cell<bool>>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let loser_dropped = Rc::new(Cell::new(false));
        let flag = DropFlag(Rc::clone(&loser_dropped));
        let r2 = Rc::clone(&r);
        let timed_out_err = timeout(&r, Duration::from_millis(10), async move {
            let _flag = flag;
            sleep(&r2, Duration::from_secs(60)).await;
        })
        .await
        .unwrap_err();

        (slept_elapsed, fast_val, timed_out_err, loser_dropped.get())
    });

    assert_eq!(fast_val, 42);
    assert_eq!(timed_out_err, TimedOut(Duration::from_millis(10)));
    assert!(dropped_loser);
    assert!(slept_elapsed >= Duration::from_millis(25));
    assert!(state.park_calls.get() >= 2);
}

#[test]
fn react_runs_due_timer_wakers_before_driver_wait() {
    let driver = SimDriver::new();
    let state = Rc::clone(&driver.state);
    let reactor = Rc::new(CoreReactor::new(driver));

    let log = Arc::clone(&state.wait_events);
    let now = reactor.clock().now();
    let waker = Waker::from(Arc::new(RecordingWaker {
        label: "timer_wake",
        log,
    }));
    let _id = reactor.insert_timer(now, waker);

    let parked = reactor.react(|| None, false).unwrap();
    assert!(!parked);
    assert_eq!(*state.wait_events.lock().unwrap(), ["timer_wake", "wait"]);
}

#[test]
fn react_retries_on_deferred_and_fired_latency_timer_without_double_parking() {
    for trigger_fired in [false, true] {
        let driver = SimDriver::new();
        let state = Rc::clone(&driver.state);
        let reactor = Rc::new(CoreReactor::new(driver));
        reactor.inform_latency_queues(true);

        let now = reactor.clock().now();
        let first_woken = Arc::new(AtomicFlagWaker(std::sync::atomic::AtomicBool::new(false)));
        let first = reactor.insert_timer(
            now.checked_add(Duration::from_millis(5)).unwrap(),
            Waker::from(Arc::clone(&first_woken)),
        );
        assert!(first.is_latency());
        assert_eq!(state.hastened_deadlines.borrow().len(), 1);

        let retry_woken = Arc::new(AtomicFlagWaker(std::sync::atomic::AtomicBool::new(false)));
        {
            let r = Rc::clone(&reactor);
            let st = Rc::clone(&state);
            let flag = Arc::clone(&retry_woken);
            *state.on_wait.borrow_mut() = Some(alloc::boxed::Box::new(move || {
                let cur = r.clock().now();
                let id = r.insert_timer(cur, Waker::from(flag));
                assert!(id.is_latency());
                if trigger_fired {
                    st.latency_fired_once.set(true);
                } else {
                    st.latency_deferred_once.set(true);
                }
            }));
        }

        let parked = reactor.react(|| None, true).unwrap();
        assert!(
            parked,
            "retry pass must preserve Ok(true) (trigger_fired={trigger_fired})"
        );
        assert_eq!(
            state.park_calls.get(),
            1,
            "retry pass must not park a second time (trigger_fired={trigger_fired})"
        );
        assert_eq!(state.wait_calls.get(), 2);
        assert!(first_woken.0.load(std::sync::atomic::Ordering::Relaxed));
        assert!(retry_woken.0.load(std::sync::atomic::Ordering::Relaxed));
        assert!(crate::reactor::internal::defer_next_react_recheck(&reactor));
    }
}

#[test]
fn update_timer_waker_releases_borrow_before_cloning_replacement_waker() {
    use core::task::{RawWaker, RawWakerVTable};

    std::thread_local! {
        static CLONE_HOOK: RefCell<Option<alloc::boxed::Box<dyn FnOnce()>>> =
            const { RefCell::new(None) };
        static DROP_HOOK: RefCell<Option<alloc::boxed::Box<dyn FnOnce()>>> =
            const { RefCell::new(None) };
    }

    struct HookData;

    /// # Safety
    /// `data` is an `Arc<HookData>` pointer produced by `Arc::into_raw` with a
    /// matching `Arc::from_raw` in `drop_waker` and `Arc::increment_strong_count`
    /// in `clone_waker`.
    #[allow(unsafe_code)]
    unsafe fn clone_waker(data: *const ()) -> RawWaker {
        if let Some(hook) = CLONE_HOOK.with(|cell| cell.borrow_mut().take()) {
            hook();
        }
        unsafe { Arc::increment_strong_count(data.cast::<HookData>()) };
        RawWaker::new(data, &VTABLE)
    }

    /// # Safety
    /// Consumes one `Arc<HookData>` reference produced by `Arc::into_raw` or
    /// `clone_waker`.
    #[allow(unsafe_code)]
    unsafe fn wake_waker(data: *const ()) {
        unsafe { drop_waker(data) };
    }

    fn wake_by_ref(_data: *const ()) {}

    /// # Safety
    /// Consumes one `Arc<HookData>` reference produced by `Arc::into_raw` or
    /// `clone_waker`.
    #[allow(unsafe_code)]
    unsafe fn drop_waker(data: *const ()) {
        if let Some(hook) = DROP_HOOK.with(|cell| cell.borrow_mut().take()) {
            hook();
        }
        drop(unsafe { Arc::from_raw(data.cast::<HookData>()) });
    }

    static VTABLE: RawWakerVTable =
        RawWakerVTable::new(clone_waker, wake_waker, wake_by_ref, drop_waker);

    /// Builds a `Waker` backed by `VTABLE`, which preserves `Arc<HookData>`
    /// reference counts across clone, wake, and drop.
    #[allow(unsafe_code)]
    fn make_hook_waker() -> Waker {
        let ptr = Arc::into_raw(Arc::new(HookData)).cast::<()>();
        unsafe { Waker::from_raw(RawWaker::new(ptr, &VTABLE)) }
    }

    let _clear_hooks = scopeguard::guard((), |()| {
        CLONE_HOOK.with(|cell| {
            let _ = cell.borrow_mut().take();
        });
        DROP_HOOK.with(|cell| {
            let _ = cell.borrow_mut().take();
        });
    });

    let driver = SimDriver::new();
    let reactor = Rc::new(CoreReactor::new(driver));
    let deadline = reactor
        .clock()
        .now()
        .checked_add(Duration::from_secs(10))
        .unwrap();

    let id = reactor.insert_timer(deadline, Waker::noop().clone());
    let extra = Rc::new(Cell::new(None));
    CLONE_HOOK.with(|cell| {
        let r = Rc::clone(&reactor);
        let extra = Rc::clone(&extra);
        *cell.borrow_mut() = Some(alloc::boxed::Box::new(move || {
            assert!(r.timer_exists(id));
            let other = r.insert_timer(deadline, Waker::noop().clone());
            extra.set(Some(other));
        }));
    });
    let replacement = make_hook_waker();
    let displaced = reactor
        .update_timer_waker(id, &replacement)
        .expect("timer must still be live");
    assert!(displaced.is_some());
    assert!(extra
        .get()
        .is_some_and(|other| reactor.remove_timer(other).is_some()));

    assert!(
        reactor
            .update_timer_waker(id, &replacement)
            .expect("same-waker update must succeed")
            .is_none(),
        "matching waker must not displace or clone"
    );

    let drop_checked = Rc::new(Cell::new(false));
    CLONE_HOOK.with(|cell| {
        let r = Rc::clone(&reactor);
        let checked = Rc::clone(&drop_checked);
        *cell.borrow_mut() = Some(alloc::boxed::Box::new(move || {
            assert!(r.remove_timer(id).is_some());
            DROP_HOOK.with(|drop_cell| {
                let r2 = Rc::clone(&r);
                *drop_cell.borrow_mut() = Some(alloc::boxed::Box::new(move || {
                    assert!(!r2.timer_exists(id));
                    let tmp = r2.insert_timer(deadline, Waker::noop().clone());
                    assert!(r2.remove_timer(tmp).is_some());
                    checked.set(true);
                }));
            });
        }));
    });
    let removed_during_clone = make_hook_waker();
    assert!(
        reactor
            .update_timer_waker(id, &removed_during_clone)
            .is_none(),
        "removing the timer inside Waker::clone must return None"
    );
    assert!(
        drop_checked.get(),
        "unused replacement clone must drop outside the timers borrow"
    );
}

#[test]
fn reentrant_timer_waker_can_insert_and_remove_timers_without_borrow_conflict() {
    let driver = SimDriver::new();
    let reactor = Rc::new(CoreReactor::new(driver));

    std::thread_local! {
        static REENTRANT_ACTION: RefCell<Option<alloc::boxed::Box<dyn FnOnce()>>> =
            const { RefCell::new(None) };
    }

    struct TriggerAction;
    impl Wake for TriggerAction {
        fn wake(self: Arc<Self>) {
            if let Some(action) = REENTRANT_ACTION.with(|cell| cell.borrow_mut().take()) {
                action();
            }
        }
    }

    let inserted_in_waker = Rc::new(Cell::new(None));
    let victim = reactor.insert_timer(
        reactor
            .clock()
            .now()
            .checked_add(Duration::from_secs(5))
            .unwrap(),
        Waker::noop().clone(),
    );
    REENTRANT_ACTION.with(|cell| {
        let r = Rc::clone(&reactor);
        let out = Rc::clone(&inserted_in_waker);
        *cell.borrow_mut() = Some(alloc::boxed::Box::new(move || {
            assert!(r.remove_timer(victim).is_some());
            let new_id = r.insert_timer(
                r.clock()
                    .now()
                    .checked_add(Duration::from_secs(10))
                    .unwrap(),
                Waker::noop().clone(),
            );
            out.set(Some(new_id));
        }));
    });

    let _due = reactor.insert_timer(reactor.clock().now(), Waker::from(Arc::new(TriggerAction)));
    assert_eq!(reactor.process_timers(), 1);
    assert!(!reactor.timer_exists(victim));
    let new_id = inserted_in_waker
        .get()
        .expect("reentrant waker did not run");
    assert!(reactor.timer_exists(new_id));
    assert!(reactor.remove_timer(new_id).is_some());
}

#[test]
fn timer_lifecycle_and_post_reactor_drop_semantics() {
    let driver = SimDriver::new();
    let clock = driver.clock().clone();
    let reactor = Rc::new(CoreReactor::new(driver));

    let t0 = clock.now();
    let mut past = Timer::at(&reactor, t0);
    let mut future = Timer::new(&reactor, Duration::from_millis(50));
    let mut forever = Timer::new(&reactor, Duration::MAX);
    assert_eq!(forever.deadline(), None);

    let mut cx = Context::from_waker(Waker::noop());
    assert_eq!(Pin::new(&mut past).poll(&mut cx), Poll::Ready(t0));
    assert_eq!(Pin::new(&mut future).poll(&mut cx), Poll::Pending);
    assert_eq!(Pin::new(&mut forever).poll(&mut cx), Poll::Pending);

    let id = crate::timer::internal::timer_id(&future).unwrap();
    assert!(reactor.timer_exists(id));
    assert!(crate::timer::internal::timer_has_parked(&forever));

    future.reset(Duration::from_millis(10));
    let new_id = crate::timer::internal::timer_id(&future).unwrap();
    assert!(!reactor.timer_exists(id));
    assert!(reactor.timer_exists(new_id));

    drop(reactor);

    clock.advance(Duration::from_millis(20));
    let expected_deadline = future.deadline().unwrap();
    assert_eq!(
        Pin::new(&mut future).poll(&mut cx),
        Poll::Ready(expected_deadline)
    );
    assert_eq!(Pin::new(&mut forever).poll(&mut cx), Poll::Pending);
    assert!(!crate::timer::internal::timer_has_parked(&forever));

    let mut unexpired = future;
    unexpired.reset(Duration::from_secs(10));
    assert_eq!(Pin::new(&mut unexpired).poll(&mut cx), Poll::Pending);
    assert!(crate::timer::internal::timer_id(&unexpired).is_none());
}
