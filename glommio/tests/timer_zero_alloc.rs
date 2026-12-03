//! Empirical allocation guard verifying that creating, arming, and cancelling
//! 1000 concurrent `Timer::at` futures sharing a distant deadline on a wheel
//! warmed to 1001 live entries performs zero heap allocations on the executor
//! thread.

use glommio::{timer::Timer, LocalExecutorBuilder, Placement};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Waker},
    time::{Duration, Instant},
};

struct CountingAlloc;

/// Target `pthread_self()` identifier while counting allocations on the
/// executor thread, or `0` when counting is disabled. Filtering by thread ID
/// without allocating prevents background `BlockingThreadPool` startup
/// allocations on other threads from flaking the check.
static COUNTING_TID: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

/// Returns the current thread's opaque POSIX thread identifier as a `usize`
/// without allocating.
///
/// SAFETY: `libc::pthread_self()` is always safe to call, never allocates,
/// and returns the calling thread's identifier on both glibc and musl.
#[inline]
fn current_tid() -> usize {
    unsafe { libc::pthread_self() as usize }
}

#[inline]
fn record_if_counting() {
    let tid = COUNTING_TID.load(Ordering::Relaxed);
    if tid != 0 && tid == current_tid() {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_if_counting();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_if_counting();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_if_counting();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[test]
fn inline_timer_arm_and_cancel_performs_zero_heap_allocations() {
    let ex = LocalExecutorBuilder::new(Placement::Unbound)
        .make()
        .unwrap();
    ex.run(async {
        let waker = Waker::noop().clone();
        let mut cx = Context::from_waker(&waker);

        let deadline = Instant::now() + Duration::from_secs(3600);
        let mut timers: Vec<Option<Timer>> = Vec::with_capacity(1001);
        for _ in 0..1001 {
            let mut t = Timer::at(deadline);
            assert!(Pin::new(&mut t).poll(&mut cx).is_pending());
            timers.push(Some(t));
        }
        timers.pop();

        let tid = current_tid();
        assert_ne!(tid, 0, "pthread_self() must return a non-zero thread id");
        ALLOCS.store(0, Ordering::SeqCst);
        COUNTING_TID.store(tid, Ordering::SeqCst);
        for _ in 0..5 {
            for slot in &mut timers {
                let mut t = Timer::at(deadline);
                assert!(Pin::new(&mut t).poll(&mut cx).is_pending());
                *slot = Some(t);
            }
        }
        COUNTING_TID.store(0, Ordering::SeqCst);
        let allocs = ALLOCS.load(Ordering::SeqCst);

        drop(timers);
        assert_eq!(
            allocs, 0,
            "expected zero heap allocations when arming and cancelling inline Timer futures"
        );
    });
}
