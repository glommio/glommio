//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Linux `io_uring` backend and thread-local context slot driving
//! `glommio_core::executor::CoreExecutor`.

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use glommio_core::{
    executor::{
        CoreContext, ExecutorBackend, LocalContextSlot, TaskQueueHandle, WeakExecutorBackend,
    },
    time::StdClock,
    Latency,
};

use crate::{
    executor::{
        stall::{StallDetector, StallDetectorGuard},
        UnobservedPanic,
    },
    net::dns::{LazyDnsResolver, ShardDnsResolver},
    reactor, sys, IoRequirements,
};

const STD_CLOCK: StdClock = StdClock;

#[cfg(any(not(nightly), not(feature = "native-tls")))]
thread_local! {
    static EXECUTOR: Cell<*const CoreContext<LinuxBackend>> = const { Cell::new(std::ptr::null()) };
}

#[cfg(all(nightly, feature = "native-tls"))]
#[thread_local]
static mut LOCAL_EX: *const CoreContext<LinuxBackend> = std::ptr::null();

/// Thread-local context slot storing the active [`CoreContext<LinuxBackend>`]
/// pointer for the current OS thread.
pub(crate) struct LinuxSlot;

/// # Safety
/// On stable builds, storage is a private `std::thread_local! Cell` typed
/// exclusively for `CoreContext<LinuxBackend>`; on `nightly` with
/// `native-tls`, storage is a private `#[thread_local] static mut` typed
/// exclusively for `CoreContext<LinuxBackend>`. Both are strictly
/// thread-local, never shared with another backend or written outside
/// `swap_current_ptr`, start as null, return the exact prior pointer on swap,
/// and never reenter executor or task operations.
unsafe impl LocalContextSlot<LinuxBackend> for LinuxSlot {
    #[inline(always)]
    fn current_ptr() -> *const CoreContext<LinuxBackend> {
        #[cfg(any(not(nightly), not(feature = "native-tls")))]
        {
            EXECUTOR.with(Cell::get)
        }

        #[cfg(all(nightly, feature = "native-tls"))]
        unsafe {
            LOCAL_EX
        }
    }

    #[inline(always)]
    unsafe fn swap_current_ptr(
        next: *const CoreContext<LinuxBackend>,
    ) -> *const CoreContext<LinuxBackend> {
        #[cfg(any(not(nightly), not(feature = "native-tls")))]
        {
            EXECUTOR.with(|slot| slot.replace(next))
        }

        #[cfg(all(nightly, feature = "native-tls"))]
        {
            let previous = LOCAL_EX;
            LOCAL_EX = next;
            previous
        }
    }
}

/// Linux `io_uring` backend supplying reactor polling, DNS resolution, stall
/// detection, and unobserved-panic policy to `CoreExecutor`.
#[derive(Debug)]
pub(crate) struct LinuxBackend {
    id: usize,
    reactor: Rc<reactor::Reactor>,
    dns: RefCell<LazyDnsResolver>,
    on_unobserved_panic: UnobservedPanic,
    /// Shared so a queue slice can hold the detector without borrowing this
    /// cell, which a task can replace through `LocalExecutor::detect_stalls`.
    stall_detector: RefCell<Option<Rc<StallDetector>>>,
    has_stall_detector: Cell<bool>,
}

impl LinuxBackend {
    pub(crate) fn new(
        id: usize,
        reactor: Rc<reactor::Reactor>,
        dns: LazyDnsResolver,
        on_unobserved_panic: UnobservedPanic,
        stall_detector: Option<Rc<StallDetector>>,
    ) -> Self {
        let has_stall_detector = stall_detector.is_some();
        Self {
            id,
            reactor,
            dns: RefCell::new(dns),
            on_unobserved_panic,
            stall_detector: RefCell::new(stall_detector),
            has_stall_detector: Cell::new(has_stall_detector),
        }
    }

    #[inline(always)]
    pub(crate) fn reactor(&self) -> &Rc<reactor::Reactor> {
        &self.reactor
    }

    #[inline]
    pub(crate) fn dns_resolver(&self) -> Option<Rc<RefCell<ShardDnsResolver>>> {
        self.dns.borrow_mut().get_or_init()
    }

    #[inline]
    pub(crate) fn on_unobserved_panic(&self) -> UnobservedPanic {
        self.on_unobserved_panic.clone()
    }

    pub(crate) fn set_stall_detector(&self, detector: Option<Rc<StallDetector>>) {
        self.has_stall_detector.set(detector.is_some());
        self.stall_detector.replace(detector);
    }
}

/// Weak handle stored inside `CoreTaskRegistry` so tasks cleaned up outside
/// `LocalExecutor::run` can recover `Reactor` context without retaining the
/// executor alive.
#[derive(Debug)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct WeakLinuxBackend {
    id: usize,
    reactor: Weak<reactor::Reactor>,
    on_unobserved_panic: UnobservedPanic,
}

impl WeakExecutorBackend<LinuxBackend> for WeakLinuxBackend {
    fn upgrade(&self) -> Option<LinuxBackend> {
        Some(LinuxBackend {
            id: self.id,
            reactor: self.reactor.upgrade()?,
            dns: RefCell::new(LazyDnsResolver::unavailable()),
            on_unobserved_panic: self.on_unobserved_panic.clone(),
            stall_detector: RefCell::new(None),
            has_stall_detector: Cell::new(false),
        })
    }
}

impl ExecutorBackend for LinuxBackend {
    type Clock = StdClock;
    type Slot = LinuxSlot;
    type TaskHooks = crate::task::LinuxTaskHooks;
    type Weak = WeakLinuxBackend;
    type Error = std::io::Error;
    type QueueContext = IoRequirements;
    type SliceGuard = StallDetectorGuard;

    #[inline(always)]
    fn clock(&self) -> &Self::Clock {
        &STD_CLOCK
    }

    fn downgrade(&self) -> Self::Weak {
        WeakLinuxBackend {
            id: self.id,
            reactor: Rc::downgrade(&self.reactor),
            on_unobserved_panic: self.on_unobserved_panic.clone(),
        }
    }

    #[inline(always)]
    fn need_preempt(&self) -> bool {
        self.reactor.need_preempt()
    }

    #[inline(always)]
    fn prepare_round_iteration(&self) {
        self.reactor.install_eventfd();
    }

    fn react(
        &self,
        timeout: impl Fn() -> Option<Duration>,
        may_sleep: bool,
    ) -> Result<bool, Self::Error> {
        self.reactor.react(timeout, may_sleep)
    }

    fn spin_poll(&self) -> Result<bool, Self::Error> {
        self.reactor.spin_poll_io()
    }

    fn inform_latency_queues(&self, exist: bool) {
        self.reactor.inform_latency_queues(exist);
    }

    fn tighten_preempt_timer(&self, latency: Duration) {
        self.reactor.tighten_preempt_timer(latency);
    }

    fn enter_queue(&self, handle: TaskQueueHandle, latency: Latency) -> Self::QueueContext {
        let prev = self.reactor.io_requirements();
        self.reactor
            .inform_io_requirements(IoRequirements::new(latency, handle.index()));
        prev
    }

    fn restore_queue(&self, prev: Self::QueueContext) {
        self.reactor.inform_io_requirements(prev);
    }

    #[inline(always)]
    fn wants_slice_guard(&self) -> bool {
        self.has_stall_detector.get()
    }

    fn enter_slice(
        &self,
        handle: TaskQueueHandle,
        name: String,
        start: Instant,
        preempt_duration: Duration,
    ) -> Option<Self::SliceGuard> {
        let detector = self.stall_detector.borrow().clone();
        detector.and_then(|d| d.enter_task_queue(handle, name, start, preempt_duration))
    }

    #[inline(always)]
    fn before_park(&self) {
        #[cfg(test)]
        if let Some(hook) = super::BEFORE_PARK.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
    }

    #[inline(always)]
    fn wants_idle(&self) -> bool {
        self.reactor.idle_workers.has_workers()
    }

    fn on_idle(&self) {
        self.reactor.idle_workers.run();
    }

    fn on_shutdown(&self) {
        sys::get_sleep_notifier_for(self.id)
            .expect("executor's sleep notifier disappeared before shutdown")
            .close_foreign_wakes();
        self.reactor.idle_workers.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    use glommio_core::{__private::executor::context_enter, executor::CoreContext};

    use super::LinuxBackend;
    use crate::executor::LocalExecutor;

    #[test]
    fn restores_previous_context_on_return_and_unwind() {
        let outer = LocalExecutor::default();
        let inner = LocalExecutor::default();
        assert!(!CoreContext::<LinuxBackend>::is_slot_set());
        context_enter(outer.core.context(), || {
            context_enter(inner.core.context(), || {
                assert!(CoreContext::<LinuxBackend>::with_current(
                    |ex| std::ptr::eq(ex, inner.core.context())
                ));
            });
            assert!(CoreContext::<LinuxBackend>::with_current(
                |ex| std::ptr::eq(ex, outer.core.context())
            ));
            let result = catch_unwind(AssertUnwindSafe(|| {
                context_enter(inner.core.context(), || {
                    assert!(CoreContext::<LinuxBackend>::with_current(
                        |ex| std::ptr::eq(ex, inner.core.context())
                    ));
                    panic!("unwind the inner executor scope");
                });
            }));
            assert!(result.is_err());
            assert!(CoreContext::<LinuxBackend>::with_current(
                |ex| std::ptr::eq(ex, outer.core.context())
            ));
        });
        assert!(!CoreContext::<LinuxBackend>::is_slot_set());
    }

    #[test]
    fn executor_context_is_thread_local() {
        let executor = LocalExecutor::default();
        context_enter(executor.core.context(), || {
            std::thread::spawn(|| {
                assert!(CoreContext::<LinuxBackend>::try_with_current(|ex| ex.id()).is_none())
            })
            .join()
            .unwrap();
            assert_eq!(
                CoreContext::<LinuxBackend>::with_current(|ex| ex.id()),
                executor.id()
            );
        });
    }

    #[test]
    fn absent_executor_preserves_optional_and_required_access() {
        assert!(CoreContext::<LinuxBackend>::try_with_current(|_| {
            panic!("no executor is installed")
        })
        .is_none());
        assert!(crate::executor::executor_id().is_none());
        futures_lite::future::block_on(async {
            crate::yield_if_needed().await;
            crate::executor().yield_task_queue_now().await;
        });
        assert!(!crate::executor().need_preempt());
    }

    #[test]
    fn nested_run_rejection_preserves_outer_executor() {
        let outer = LocalExecutor::default();
        let inner = LocalExecutor::default();
        outer.run(async {
            let result = catch_unwind(AssertUnwindSafe(|| inner.run(async {})));
            assert!(result.is_err());
            assert_eq!(crate::executor::executor_id(), Some(outer.id()));
        });
        assert!(crate::executor::executor_id().is_none());
    }
}
