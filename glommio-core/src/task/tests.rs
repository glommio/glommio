//! Unit and Miri tests for `glommio_core::task`.

use alloc::{collections::VecDeque, format, rc::Rc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    future::Future,
    mem,
    pin::{pin, Pin},
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

use super::{spawn_local, ForeignWake, JoinHandle, LocalOnlyWake, Task, TaskRegistry};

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
    assert_eq!(mem::size_of::<Task>(), mem::size_of::<NonNull<()>>());
    assert_eq!(
        mem::size_of::<JoinHandle<()>>(),
        mem::size_of::<NonNull<()>>()
    );
    assert_eq!(mem::size_of::<LocalOnlyWake>(), 0);

    let registry = pin!(TaskRegistry::<()>::default());
    let (task, handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
        0,
        7,
        registry.as_ref(),
        async { 42u32 },
        drop,
        false,
    );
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
    let registry = pin!(TaskRegistry::<()>::default());
    let sink: Collected = Default::default();

    let s = sink.clone();
    let (runnable, mut handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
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
    let (runnable, mut handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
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
    let (runnable, mut handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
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
    let (runnable, mut handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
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
    let (runnable, mut handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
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
    let (runnable, mut handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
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
}

#[test]
fn detached_output_is_dropped_without_leak() {
    let registry = pin!(TaskRegistry::<()>::default());
    let output_drops = Rc::new(Cell::new(0));
    let flag = output_drops.clone();
    let (runnable, handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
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
        let (runnable, handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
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
            spawn_local::<_, _, _, LocalOnlyWake, _>(0, 0, registry.as_ref(), future, drop, false);
        runnable.run();
        handle
    };
    assert_eq!(stack_drops.get(), 1);
    drop(stack_handle);
}

#[test]
fn synchronous_schedule_and_destructor_reentry() {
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
    let (task, handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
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

    impl ForeignWake for MockForeignWake {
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

    let (runnable, mut handle) = spawn_local::<_, _, _, LocalOnlyWake, _>(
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
    static OWNER_ID: AtomicUsize = AtomicUsize::new(1);
    static SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);

    struct ThreadedWake;

    impl ForeignWake for ThreadedWake {
        fn current_executor_id() -> Option<usize> {
            if SHUTDOWN_DONE.load(Ordering::Acquire) {
                None
            } else {
                Some(OWNER_ID.load(Ordering::Acquire))
            }
        }

        fn queue_foreign_wake(
            _executor_id: usize,
            _latency_matters: bool,
            _make_waker: impl FnOnce() -> Waker,
        ) {
        }
    }

    OWNER_ID.store(1, Ordering::Release);
    SHUTDOWN_DONE.store(false, Ordering::Release);

    let future_drops = Rc::new(Cell::new(0));
    let saved = Rc::new(RefCell::new(None));
    let waker = {
        let registry = pin!(TaskRegistry::<()>::default());
        let (runnable, handle) = spawn_local::<_, _, _, ThreadedWake, _>(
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
    SHUTDOWN_DONE.store(true, Ordering::Release);

    std::thread::spawn(move || drop(waker))
        .join()
        .expect("foreign thread waker drop must not panic");
}
