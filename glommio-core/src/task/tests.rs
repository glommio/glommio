//! Unit and Miri tests for `glommio_core::task`.

use alloc::{collections::VecDeque, format, rc::Rc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    future::Future,
    mem,
    pin::{pin, Pin},
    ptr::NonNull,
    task::{Context, Poll, Waker},
};

use super::{spawn_local, spawn_local_unchecked, ForeignWake, JoinHandle, Task, TaskRegistry};

std::thread_local! {
    static TEST_OWNER: Cell<Option<usize>> = const { Cell::new(None) };
}

struct OwnerScope {
    prev: Option<usize>,
}

impl OwnerScope {
    fn enter(id: usize) -> Self {
        let prev = TEST_OWNER.with(|slot| slot.replace(Some(id)));
        Self { prev }
    }
}

impl Drop for OwnerScope {
    fn drop(&mut self) {
        TEST_OWNER.with(|slot| slot.set(self.prev));
    }
}

struct TestWake;

/// # Safety
/// `TEST_OWNER` is thread-local, so `current_executor_id` returns `Some(id)`
/// exclusively on the thread currently inside `OwnerScope::enter(id)` and
/// `None` on every other thread. `queue_foreign_wake` never invokes
/// `make_waker`.
unsafe impl ForeignWake for TestWake {
    #[inline]
    fn current_executor_id() -> Option<usize> {
        TEST_OWNER.with(Cell::get)
    }

    #[inline]
    fn queue_foreign_wake(
        _executor_id: usize,
        _latency_matters: bool,
        _make_waker: impl FnOnce() -> Waker,
    ) {
    }
}

fn poll_once<R>(handle: &mut JoinHandle<R>) -> Poll<Option<R>> {
    let mut cx = Context::from_waker(Waker::noop());
    Pin::new(handle).poll(&mut cx)
}

type Collected = Rc<RefCell<Vec<Task>>>;

struct DropFlag(Rc<Cell<usize>>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

struct PendingFuture<const N: usize> {
    polls: Rc<Cell<usize>>,
    saved_waker: Rc<RefCell<Option<Waker>>>,
    _drop: DropFlag,
    _pad: [u8; N],
}

impl<const N: usize> Future for PendingFuture<N> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.polls.set(self.polls.get() + 1);
        *self.saved_waker.borrow_mut() = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[test]
fn layout_and_debug_invariants() {
    let _owner = OwnerScope::enter(0);
    assert_eq!(mem::size_of::<Task>(), mem::size_of::<NonNull<()>>());
    assert_eq!(
        mem::size_of::<JoinHandle<()>>(),
        mem::size_of::<NonNull<()>>()
    );
    assert_eq!(mem::size_of::<TestWake>(), 0);

    let registry = pin!(TaskRegistry::<()>::default());
    let (task, handle) =
        spawn_local::<_, _, _, TestWake, _>(0, 7, registry.as_ref(), async { 42u32 }, drop, false);
    assert_eq!(task.task_queue_index(), 7);
    assert!(!task.is_cancelled());
    assert!(!handle.is_finished());

    let task_dbg = format!("{task:?}");
    let handle_dbg = format!("{handle:?}");
    assert!(task_dbg.contains("Task"));
    assert!(task_dbg.contains("thread_id: 0"));
    assert!(handle_dbg.contains("JoinHandle"));

    drop(task);
    drop(handle);
}

#[test]
fn run_to_completion_inline_and_boxed() {
    let _owner = OwnerScope::enter(0);
    let registry = pin!(TaskRegistry::<()>::default());
    let sink: Collected = Default::default();

    let s = sink.clone();
    let (runnable, mut handle) = spawn_local::<_, _, _, TestWake, _>(
        0,
        0,
        registry.as_ref(),
        async { 123u32 },
        move |t| s.borrow_mut().push(t),
        false,
    );
    assert!(!runnable.run());
    assert!(handle.is_finished());
    assert_eq!(poll_once(&mut handle), Poll::Ready(Some(123)));
    assert!(sink.borrow().is_empty());

    let buf = [9u8; 4096];
    let big = async move { buf[0] as u32 };
    assert!(mem::size_of_val(&big) >= 2048);
    let s = sink.clone();
    let (runnable, mut handle) = spawn_local::<_, _, _, TestWake, _>(
        0,
        1,
        registry.as_ref(),
        big,
        move |t| s.borrow_mut().push(t),
        true,
    );
    assert!(!runnable.run());
    assert_eq!(poll_once(&mut handle), Poll::Ready(Some(9)));
    assert!(sink.borrow().is_empty());
}

#[test]
fn yield_reschedules_and_completes() {
    let _owner = OwnerScope::enter(0);
    struct YieldOnce(bool);

    impl Future for YieldOnce {
        type Output = u32;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u32> {
            if self.0 {
                Poll::Ready(55)
            } else {
                self.0 = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    let registry = pin!(TaskRegistry::<()>::default());
    let sink: Collected = Default::default();
    let s = sink.clone();
    let (runnable, mut handle) = spawn_local::<_, _, _, TestWake, _>(
        0,
        0,
        registry.as_ref(),
        YieldOnce(false),
        move |t| s.borrow_mut().push(t),
        false,
    );

    assert!(runnable.run());
    let next = sink.borrow_mut().pop().expect("task must reschedule");
    assert!(!next.run());
    assert_eq!(poll_once(&mut handle), Poll::Ready(Some(55)));
    assert!(sink.borrow().is_empty());
}

#[test]
fn cancel_and_cancel_in_place_drop_future_without_repolling() {
    let _owner = OwnerScope::enter(0);
    let registry = pin!(TaskRegistry::<()>::default());
    let sink: Collected = Default::default();

    let drops = Rc::new(Cell::new(0));
    let polls = Rc::new(Cell::new(0));
    let saved = Rc::new(RefCell::new(None));
    let future = PendingFuture::<0> {
        polls: polls.clone(),
        saved_waker: saved.clone(),
        _drop: DropFlag(drops.clone()),
        _pad: [],
    };
    let s = sink.clone();
    let (runnable, mut handle) = spawn_local::<_, _, _, TestWake, _>(
        0,
        0,
        registry.as_ref(),
        future,
        move |t| s.borrow_mut().push(t),
        false,
    );
    runnable.run();
    assert_eq!(polls.get(), 1);
    assert_eq!(drops.get(), 0);

    handle.cancel();
    assert!(handle.is_finished());
    assert_eq!(drops.get(), 0, "cancel defers future drop to cleanup run");
    let cleanup = sink
        .borrow_mut()
        .pop()
        .expect("cancel must schedule cleanup");
    assert!(cleanup.is_cancelled());
    assert!(!cleanup.run());
    assert_eq!(drops.get(), 1);
    assert_eq!(polls.get(), 1);
    assert_eq!(poll_once(&mut handle), Poll::Ready(None));
    drop(saved.borrow_mut().take());

    let drops = Rc::new(Cell::new(0));
    let polls = Rc::new(Cell::new(0));
    let saved = Rc::new(RefCell::new(None));
    let future = PendingFuture::<4096> {
        polls: polls.clone(),
        saved_waker: saved.clone(),
        _drop: DropFlag(drops.clone()),
        _pad: [0; 4096],
    };
    let s = sink.clone();
    let (runnable, mut handle) = spawn_local::<_, _, _, TestWake, _>(
        0,
        0,
        registry.as_ref(),
        future,
        move |t| s.borrow_mut().push(t),
        false,
    );
    runnable.run();
    assert_eq!(drops.get(), 0);

    handle.cancel_in_place();
    assert_eq!(
        drops.get(),
        1,
        "cancel_in_place drops idle future immediately"
    );
    assert_eq!(poll_once(&mut handle), Poll::Ready(None));
    let cleanup = sink.borrow_mut().pop().expect("cleanup runnable scheduled");
    cleanup.run();
    assert_eq!(drops.get(), 1);
    assert_eq!(polls.get(), 1);
    drop(saved.borrow_mut().take());
}

#[test]
fn self_waker_registered_and_notified_on_cancel() {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    struct CountWake(AtomicUsize);

    impl Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let _owner = OwnerScope::enter(0);
    let registry = pin!(TaskRegistry::<()>::default());
    let sink: Collected = Default::default();
    let polls = Rc::new(Cell::new(0));
    let saved = Rc::new(RefCell::new(None));
    let future = PendingFuture::<0> {
        polls: polls.clone(),
        saved_waker: saved.clone(),
        _drop: DropFlag(Rc::new(Cell::new(0))),
        _pad: [],
    };
    let s = sink.clone();
    let (runnable, mut handle) = spawn_local::<_, _, _, TestWake, _>(
        0,
        0,
        registry.as_ref(),
        future,
        move |t| s.borrow_mut().push(t),
        false,
    );
    runnable.run();
    let waker = saved.borrow_mut().take().expect("task was polled");
    let mut cx = Context::from_waker(&waker);
    assert_eq!(Pin::new(&mut handle).poll(&mut cx), Poll::Pending);

    handle.cancel();
    assert_eq!(polls.get(), 1);
    let cleanup = sink.borrow_mut().pop().expect("cleanup scheduled");
    cleanup.run();
    assert_eq!(poll_once(&mut handle), Poll::Ready(None));
    assert_eq!(polls.get(), 1);

    let polls2 = Rc::new(Cell::new(0));
    let saved2 = Rc::new(RefCell::new(None));
    let future2 = PendingFuture::<0> {
        polls: polls2.clone(),
        saved_waker: saved2.clone(),
        _drop: DropFlag(Rc::new(Cell::new(0))),
        _pad: [],
    };
    let s = sink.clone();
    let (runnable2, mut handle2) = spawn_local::<_, _, _, TestWake, _>(
        0,
        0,
        registry.as_ref(),
        future2,
        move |t| s.borrow_mut().push(t),
        false,
    );
    runnable2.run();

    let awaiter_wakes = Arc::new(CountWake(AtomicUsize::new(0)));
    let awaiter_waker = Waker::from(awaiter_wakes.clone());
    let mut cx_awaiter = Context::from_waker(&awaiter_waker);
    assert_eq!(Pin::new(&mut handle2).poll(&mut cx_awaiter), Poll::Pending);

    handle2.cancel();
    assert_eq!(
        awaiter_wakes.0.load(Ordering::Relaxed),
        1,
        "join awaiter must be notified immediately on cancel before cleanup runs"
    );
    let cleanup2 = sink.borrow_mut().pop().expect("cleanup scheduled");
    cleanup2.run();
    assert_eq!(poll_once(&mut handle2), Poll::Ready(None));
    assert_eq!(polls2.get(), 1);
    drop(saved2.borrow_mut().take());
}

#[test]
fn detached_output_is_dropped_without_leak() {
    let _owner = OwnerScope::enter(0);
    let registry = pin!(TaskRegistry::<()>::default());
    let output_drops = Rc::new(Cell::new(0));
    let flag = output_drops.clone();
    let (runnable, handle) = spawn_local::<_, _, _, TestWake, _>(
        0,
        0,
        registry.as_ref(),
        async move { DropFlag(flag) },
        drop,
        false,
    );
    drop(handle);
    assert_eq!(output_drops.get(), 0);
    runnable.run();
    assert_eq!(output_drops.get(), 1);
}

#[test]
fn dropping_non_empty_pinned_registry_shuts_down_tasks() {
    let _owner = OwnerScope::enter(0);
    let future_drops = Rc::new(Cell::new(0));
    let schedule_drops = Rc::new(Cell::new(0));
    let saved_waker = Rc::new(RefCell::new(None));

    let handle_box = {
        let registry = alloc::boxed::Box::pin(TaskRegistry::<()>::default());
        let f_drops = future_drops.clone();
        let s_guard = DropFlag(schedule_drops.clone());
        let future = PendingFuture::<0> {
            polls: Rc::new(Cell::new(0)),
            saved_waker: saved_waker.clone(),
            _drop: DropFlag(f_drops),
            _pad: [],
        };
        let (runnable, handle) = spawn_local::<_, _, _, TestWake, _>(
            0,
            0,
            registry.as_ref(),
            future,
            move |_task| {
                let _ = &s_guard;
            },
            false,
        );
        runnable.run();
        assert_eq!(future_drops.get(), 0);
        assert_eq!(schedule_drops.get(), 0);
        handle
    };

    assert_eq!(future_drops.get(), 1);
    assert_eq!(schedule_drops.get(), 1);
    drop(handle_box);
    drop(saved_waker.borrow_mut().take());

    let stack_drops = Rc::new(Cell::new(0));
    let stack_handle = {
        let registry = pin!(TaskRegistry::<()>::default());
        let future = PendingFuture::<4096> {
            polls: Rc::new(Cell::new(0)),
            saved_waker: Rc::new(RefCell::new(None)),
            _drop: DropFlag(stack_drops.clone()),
            _pad: [0; 4096],
        };
        let (runnable, handle) =
            spawn_local::<_, _, _, TestWake, _>(0, 0, registry.as_ref(), future, drop, false);
        runnable.run();
        handle
    };
    assert_eq!(stack_drops.get(), 1);
    drop(stack_handle);
}

#[test]
fn synchronous_schedule_and_destructor_reentry() {
    let _owner = OwnerScope::enter(0);
    struct ReleaseOnDrop {
        slot: RefCell<Option<Task>>,
        _guard: DropFlag,
    }

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(task) = self.slot.get_mut().take() {
                task.schedule();
            }
        }
    }

    let future_drops = Rc::new(Cell::new(0));
    let schedule_drops = Rc::new(Cell::new(0));
    let registry = pin!(TaskRegistry::<()>::default());
    let holder = ReleaseOnDrop {
        slot: RefCell::new(None),
        _guard: DropFlag(schedule_drops.clone()),
    };
    let future = PendingFuture::<0> {
        polls: Rc::new(Cell::new(0)),
        saved_waker: Rc::new(RefCell::new(None)),
        _drop: DropFlag(future_drops.clone()),
        _pad: [],
    };
    let (task, handle) = spawn_local::<_, _, _, TestWake, _>(
        0,
        0,
        registry.as_ref(),
        future,
        move |t| {
            *holder.slot.borrow_mut() = Some(t);
        },
        false,
    );
    task.schedule();
    registry.request_shutdown();
    registry.cleanup_active.set(true);
    while registry.shutdown_next() {}
    registry.cleanup_active.set(false);

    assert_eq!(future_drops.get(), 1);
    assert_eq!(schedule_drops.get(), 1);
    drop(handle);
}

#[test]
fn foreign_wake_and_cleanup_bridge_no_std() {
    struct MockEntry {
        executor_id: usize,
        latency_matters: bool,
        waker: Waker,
    }

    std::thread_local! {
        static CURRENT_EXEC: Cell<Option<usize>> = const { Cell::new(None) };
        static ACCEPTING: Cell<bool> = const { Cell::new(true) };
        static DROP_ON_CLOSE_RACE: Cell<bool> = const { Cell::new(false) };
        static QUEUE: RefCell<VecDeque<MockEntry>> = const { RefCell::new(VecDeque::new()) };
    }

    struct MockForeignWake;

    /// # Safety
    /// `CURRENT_EXEC` is thread-local and this test stays on a single thread,
    /// so `current_executor_id` only ever returns `Some(id)` on the owning
    /// thread. `queue_foreign_wake` calls `make_waker` at most once and clears
    /// `ACCEPTING` before dropping a waker in the simulated close race.
    unsafe impl ForeignWake for MockForeignWake {
        fn current_executor_id() -> Option<usize> {
            CURRENT_EXEC.with(Cell::get)
        }

        fn queue_foreign_wake(
            executor_id: usize,
            latency_matters: bool,
            make_waker: impl FnOnce() -> Waker,
        ) {
            if !ACCEPTING.with(Cell::get) {
                return;
            }
            let waker = make_waker();
            if DROP_ON_CLOSE_RACE.with(|flag| flag.replace(false)) {
                ACCEPTING.with(|a| a.set(false));
                drop(waker);
                return;
            }
            QUEUE.with(|q| {
                q.borrow_mut().push_back(MockEntry {
                    executor_id,
                    latency_matters,
                    waker,
                })
            });
        }
    }

    let _reset = scopeguard::guard((), |()| {
        CURRENT_EXEC.with(|c| c.set(None));
        ACCEPTING.with(|a| a.set(true));
        DROP_ON_CLOSE_RACE.with(|f| f.set(false));
        QUEUE.with(|q| q.borrow_mut().clear());
    });

    CURRENT_EXEC.with(|c| c.set(Some(1)));
    ACCEPTING.with(|a| a.set(true));
    DROP_ON_CLOSE_RACE.with(|f| f.set(false));
    QUEUE.with(|q| q.borrow_mut().clear());

    let registry = pin!(TaskRegistry::<()>::default());
    let sink: Collected = Default::default();
    let polls = Rc::new(Cell::new(0));
    let ready = Rc::new(Cell::new(false));
    let saved = Rc::new(RefCell::new(None));

    struct GateFuture {
        polls: Rc<Cell<usize>>,
        ready: Rc<Cell<bool>>,
        saved: Rc<RefCell<Option<Waker>>>,
    }

    impl Future for GateFuture {
        type Output = u32;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u32> {
            self.polls.set(self.polls.get() + 1);
            if self.ready.get() {
                Poll::Ready(77)
            } else {
                *self.saved.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    let s = sink.clone();
    let (runnable, mut handle) = spawn_local::<_, _, _, MockForeignWake, _>(
        1,
        0,
        registry.as_ref(),
        GateFuture {
            polls: polls.clone(),
            ready: ready.clone(),
            saved: saved.clone(),
        },
        move |t| s.borrow_mut().push(t),
        true,
    );
    runnable.run();
    assert_eq!(polls.get(), 1);
    let waker = saved.borrow_mut().take().expect("waker captured");

    CURRENT_EXEC.with(|c| c.set(Some(2)));
    ready.set(true);
    waker.wake();
    assert!(
        sink.borrow().is_empty(),
        "foreign wake must not touch local queue"
    );

    let forwarded = QUEUE
        .with(|q| q.borrow_mut().pop_front())
        .expect("queued foreign wake");
    assert_eq!(forwarded.executor_id, 1);
    assert!(forwarded.latency_matters);

    CURRENT_EXEC.with(|c| c.set(Some(1)));
    forwarded.waker.wake();
    let next = sink.borrow_mut().pop().expect("owner scheduled task");
    next.run();
    assert_eq!(poll_once(&mut handle), Poll::Ready(Some(77)));

    let drops = Rc::new(Cell::new(0));
    let polls2 = Rc::new(Cell::new(0));
    let saved2 = Rc::new(RefCell::new(None));
    let s = sink.clone();
    let (runnable, handle) = spawn_local::<_, _, _, MockForeignWake, _>(
        1,
        0,
        registry.as_ref(),
        PendingFuture::<0> {
            polls: polls2.clone(),
            saved_waker: saved2.clone(),
            _drop: DropFlag(drops.clone()),
            _pad: [],
        },
        move |t| s.borrow_mut().push(t),
        false,
    );
    runnable.run();
    drop(handle);
    let waker = saved2.borrow_mut().take().expect("waker captured");

    CURRENT_EXEC.with(|c| c.set(Some(2)));
    drop(waker);
    assert_eq!(
        drops.get(),
        0,
        "foreign drop must defer future destruction to owner"
    );
    let cleanup_msg = QUEUE
        .with(|q| q.borrow_mut().pop_front())
        .expect("foreign drop must send cleanup notification");
    assert_eq!(cleanup_msg.executor_id, 1);

    CURRENT_EXEC.with(|c| c.set(Some(1)));
    cleanup_msg.waker.wake();
    let cleanup = sink.borrow_mut().pop().expect("cleanup scheduled on owner");
    assert!(cleanup.is_cancelled());
    cleanup.run();
    assert_eq!(polls2.get(), 1, "cleanup must not repoll abandoned future");
    assert_eq!(drops.get(), 1);

    let drops3 = Rc::new(Cell::new(0));
    let saved3 = Rc::new(RefCell::new(None));
    let (runnable, handle) = spawn_local::<_, _, _, MockForeignWake, _>(
        1,
        0,
        registry.as_ref(),
        PendingFuture::<0> {
            polls: Rc::new(Cell::new(0)),
            saved_waker: saved3.clone(),
            _drop: DropFlag(drops3.clone()),
            _pad: [],
        },
        drop,
        false,
    );
    runnable.run();
    drop(handle);
    let waker = saved3.borrow_mut().take().expect("waker captured");

    CURRENT_EXEC.with(|c| c.set(Some(2)));
    DROP_ON_CLOSE_RACE.with(|f| f.set(true));
    drop(waker);
    assert_eq!(drops3.get(), 0);

    CURRENT_EXEC.with(|c| c.set(Some(1)));
    registry.request_shutdown();
    registry.cleanup_active.set(true);
    while registry.shutdown_next() {}
    registry.cleanup_active.set(false);
    assert_eq!(drops3.get(), 1);
}

#[test]
fn panic_during_poll_cancels_and_drops_future() {
    let _owner = OwnerScope::enter(0);
    let registry = pin!(TaskRegistry::<()>::default());
    let drops = Rc::new(Cell::new(0));
    let flag = drops.clone();

    struct PanicFuture {
        _drop: DropFlag,
    }

    impl Future for PanicFuture {
        type Output = u32;

        fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<u32> {
            panic!("intentional poll panic");
        }
    }

    let (runnable, mut handle) = spawn_local::<_, _, _, TestWake, _>(
        0,
        0,
        registry.as_ref(),
        PanicFuture {
            _drop: DropFlag(flag),
        },
        drop,
        false,
    );
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runnable.run()));
    assert!(res.is_err());
    assert_eq!(drops.get(), 1);
    assert!(handle.is_finished());
    assert_eq!(poll_once(&mut handle), Poll::Ready(None));
}

#[test]
fn foreign_thread_drops_last_waker_after_shutdown() {
    let future_drops = Rc::new(Cell::new(0));
    let saved = Rc::new(RefCell::new(None));
    let waker = {
        let _owner = OwnerScope::enter(1);
        let registry = pin!(TaskRegistry::<()>::default());
        let (runnable, handle) = spawn_local::<_, _, _, TestWake, _>(
            1,
            0,
            registry.as_ref(),
            PendingFuture::<0> {
                polls: Rc::new(Cell::new(0)),
                saved_waker: saved.clone(),
                _drop: DropFlag(future_drops.clone()),
                _pad: [],
            },
            drop,
            false,
        );
        runnable.run();
        drop(handle);
        saved.borrow_mut().take().expect("waker captured")
    };
    assert_eq!(future_drops.get(), 1);

    std::thread::spawn(move || drop(waker))
        .join()
        .expect("foreign thread waker drop must not panic");
}

#[test]
fn foreign_thread_wake_and_drop_never_touch_owner_state() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    };

    static ACCEPTING: AtomicBool = AtomicBool::new(true);
    static FORWARDED: Mutex<VecDeque<Waker>> = Mutex::new(VecDeque::new());

    struct CrossThreadWake;

    /// # Safety
    /// `TEST_OWNER` is thread-local, so only the owning thread observes
    /// `Some(id)` while foreign threads observe `None`. `queue_foreign_wake`
    /// invokes `make_waker` at most once while `ACCEPTING` is `true` and
    /// pushes the waker to the thread-safe queue without dropping it inline.
    unsafe impl ForeignWake for CrossThreadWake {
        fn current_executor_id() -> Option<usize> {
            TEST_OWNER.with(Cell::get)
        }

        fn queue_foreign_wake(
            _executor_id: usize,
            _latency_matters: bool,
            make_waker: impl FnOnce() -> Waker,
        ) {
            if !ACCEPTING.load(Ordering::Acquire) {
                return;
            }
            let waker = make_waker();
            FORWARDED.lock().unwrap().push_back(waker);
        }
    }

    let _reset = scopeguard::guard((), |()| {
        ACCEPTING.store(false, Ordering::Release);
        FORWARDED.lock().unwrap().clear();
    });
    ACCEPTING.store(true, Ordering::Release);
    FORWARDED.lock().unwrap().clear();

    let _owner = OwnerScope::enter(7);
    let registry = pin!(TaskRegistry::<()>::default());
    let sink: Collected = Default::default();
    let drops = Rc::new(Cell::new(0));
    let polls = Rc::new(Cell::new(0));
    let saved = Rc::new(RefCell::new(None));

    let s = sink.clone();
    let (runnable, handle) = spawn_local::<_, _, _, CrossThreadWake, _>(
        7,
        0,
        registry.as_ref(),
        PendingFuture::<0> {
            polls: polls.clone(),
            saved_waker: saved.clone(),
            _drop: DropFlag(drops.clone()),
            _pad: [],
        },
        move |t| s.borrow_mut().push(t),
        false,
    );
    runnable.run();
    drop(handle);
    let waker = saved.borrow_mut().take().expect("waker captured");

    std::thread::spawn(move || {
        waker.wake();
    })
    .join()
    .expect("foreign thread wake must not panic");

    assert!(
        sink.borrow().is_empty(),
        "foreign thread wake must never invoke !Send schedule closure"
    );
    assert_eq!(polls.get(), 1);
    assert_eq!(drops.get(), 0);

    let forwarded_wake = FORWARDED
        .lock()
        .unwrap()
        .pop_front()
        .expect("foreign wake must be forwarded");
    forwarded_wake.wake();
    let resumed = sink
        .borrow_mut()
        .pop()
        .expect("owner must schedule forwarded wake");
    assert!(!resumed.is_cancelled());
    resumed.run();
    assert_eq!(polls.get(), 2);
    assert_eq!(drops.get(), 0);

    let waker2 = saved.borrow_mut().take().expect("second waker captured");
    std::thread::spawn(move || {
        drop(waker2);
    })
    .join()
    .expect("foreign thread drop must not panic");

    assert!(
        sink.borrow().is_empty(),
        "foreign thread drop must never invoke !Send schedule closure"
    );
    assert_eq!(
        drops.get(),
        0,
        "foreign thread drop must never drop !Send future"
    );

    ACCEPTING.store(false, Ordering::Release);
    let forwarded_cleanup = FORWARDED
        .lock()
        .unwrap()
        .pop_front()
        .expect("foreign drop must forward cleanup notification");
    forwarded_cleanup.wake();
    let cleanup = sink
        .borrow_mut()
        .pop()
        .expect("owner must schedule cleanup runnable");
    assert!(cleanup.is_cancelled());
    cleanup.run();
    assert_eq!(polls.get(), 2, "cleanup must not repoll abandoned future");
    assert_eq!(drops.get(), 1);
}

/// # Safety
/// `local_value`, `future_drops`, and `local_sink` are declared before
/// `registry`, so even on unwind `registry`'s `Drop` drains and destroys the
/// task's future, output, and schedule closure while `_owner` is active and
/// before any borrowed local goes out of scope.
#[test]
fn spawn_local_unchecked_supports_non_static_borrows() {
    struct BorrowedYield<'a> {
        yielded: bool,
        value: &'a u32,
        drops: &'a Cell<usize>,
    }

    impl<'a> Future for BorrowedYield<'a> {
        type Output = &'a u32;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<&'a u32> {
            if self.yielded {
                Poll::Ready(self.value)
            } else {
                self.yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    impl Drop for BorrowedYield<'_> {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    let local_value = 99u32;
    let future_drops = Cell::new(0usize);
    let local_sink: RefCell<Vec<Task>> = RefCell::new(Vec::new());
    let _owner = OwnerScope::enter(0);
    let registry = pin!(TaskRegistry::<()>::default());

    let (runnable, mut handle) = unsafe {
        spawn_local_unchecked::<_, _, _, TestWake, _>(
            0,
            0,
            registry.as_ref(),
            BorrowedYield {
                yielded: false,
                value: &local_value,
                drops: &future_drops,
            },
            |t| local_sink.borrow_mut().push(t),
            false,
        )
    };

    assert!(runnable.run());
    let next = local_sink.borrow_mut().pop().expect("task rescheduled");
    assert!(!next.run());
    assert_eq!(future_drops.get(), 1);
    assert_eq!(poll_once(&mut handle), Poll::Ready(Some(&local_value)));
    drop(handle);
}

#[test]
#[should_panic(expected = "safe spawn_local requires executor_id to match")]
fn spawn_local_rejects_inactive_executor() {
    let registry = pin!(TaskRegistry::<()>::default());
    let _ = spawn_local::<_, _, _, TestWake, _>(0, 0, registry.as_ref(), async {}, drop, false);
}

#[test]
#[should_panic(expected = "safe spawn_local requires executor_id to match")]
fn spawn_local_rejects_mismatched_executor_id() {
    let _owner = OwnerScope::enter(1);
    let registry = pin!(TaskRegistry::<()>::default());
    let _ = spawn_local::<_, _, _, TestWake, _>(2, 0, registry.as_ref(), async {}, drop, false);
}
