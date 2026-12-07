//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2022 Datadog, Inc.
//!

use crate::executor::TaskQueueHandle;
use nix::sys;
use std::{
    fmt,
    marker::PhantomData,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Store information about detected stall
pub struct StallDetection<'a> {
    /// Executor id in which the detection occurred
    pub executor: usize,
    /// The handle of the queue where the stall was detected
    pub queue_handle: TaskQueueHandle,
    /// Name of the queue
    pub queue_name: &'a str,
    /// Backtrace captured on stall detection
    pub trace: backtrace::Backtrace,
    /// Maximum allowed duration for a task execution before being considered stalled
    pub budget: Duration,
    /// Additional duration granted for task execution
    pub overage: Duration,
}

impl fmt::Debug for StallDetection<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StallDetection")
            .field("executor", &self.executor)
            .field("queue_handle", &self.queue_handle)
            .field("queue_name", &self.queue_name)
            .field("trace", &self.trace)
            .field("budget", &self.budget)
            .field("overage", &self.overage)
            .finish()
    }
}

impl fmt::Display for StallDetection<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[stall-detector -- executor {}] task queue {} went over-budget: {:#?} (budget: \
             {:#?}). Backtrace: {:#?}",
            self.executor, self.queue_name, self.overage, self.budget, self.trace,
        )
    }
}

/// Trait describing what signal to use to trigger stall detection,
/// how far past expected execution time to trigger a stall,
/// and how to handle a stall detection once triggered.
pub trait StallDetectionHandler: std::fmt::Debug + Send + Sync {
    /// How far past the preemption timer should qualify as a stall
    /// If None is returned, don't use the stall detector for this task queue.
    /// The default implementation considers anything running 10ms over
    /// expected runtime to be stalling the reactor.
    fn threshold(
        &self,
        _queue_handle: TaskQueueHandle,
        _max_expected_runtime: Duration,
    ) -> Option<Duration> {
        Some(Duration::from_millis(10))
    }

    /// What signal number to use; see values in libc::SIG*.
    /// The default is [`nix::libc::SIGUSR1`]. `SIGKILL`, `SIGSTOP`,
    /// `SIGILL`, `SIGFPE` and `SIGSEGV` cannot be handled, and enabling
    /// stall detection with one of them fails with
    /// [`std::io::ErrorKind::InvalidInput`].
    fn signal(&self) -> u8 {
        nix::libc::SIGUSR1 as u8
    }

    /// Handler called when a task exceeds its budget. The default
    /// implementation is to log a warning.
    ///
    /// **NOTE**: This callback is invoked from inside the reactor.
    /// Do not perform blocking syscalls, acquire locks, spawn tasks
    /// or otherwise block here.
    fn stall(&self, detection: StallDetection<'_>) {
        log::warn!("{detection}");
    }
}

/// Default settings for signal number, threshold and stall handler.
/// By default, the threshold to consider a task queue stalled is set to
/// 10ms over the expected run time. The default handler will log a stack trace
/// of the currently executing task queue. The default signal number is
/// [`nix::libc::SIGUSR1`].
#[derive(Debug)]
pub struct DefaultStallDetectionHandler {}

impl StallDetectionHandler for DefaultStallDetectionHandler {}

#[derive(Debug)]
pub(crate) struct StallDetector {
    timer: Arc<sys::timerfd::TimerFd>,
    stall_handler: Box<dyn StallDetectionHandler + 'static>,
    timer_handler: Option<JoinHandle<()>>,
    id: usize,
    terminated: Arc<AtomicBool>,
    signal_id: signal_hook::SigId,
    /// We don't use `signal_hook::low_level::channel` as backtraces have too
    /// many elements.
    rx: crossbeam::channel::Receiver<backtrace::BacktraceFrame>,
    /// Pins this detector to the creating thread so `pthread_kill`, the signal
    /// handler's `ThreadId` check, and `StallDetector::flush_pending_signals`
    /// always refer to the same thread.
    _not_send: PhantomData<*const ()>,
    /// Set by `install_trigger` when the trigger thread exits, used in tests
    /// to assert join completion right at entry to `unregister`.
    #[cfg(test)]
    trigger_exited: Arc<AtomicBool>,
    /// Recorded immediately before `signal_hook::low_level::unregister` in
    /// `Drop`: true only when `timer_handler` was already taken and joined.
    #[cfg(test)]
    joined_at_unregister: Arc<AtomicBool>,
}

impl StallDetector {
    pub(crate) fn new(
        executor_id: usize,
        stall_handler: Box<dyn StallDetectionHandler + 'static>,
    ) -> std::io::Result<StallDetector> {
        let sig = stall_handler.signal();
        if signal_hook::consts::FORBIDDEN.contains(&sig.into()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("signal {sig} cannot be used for stall detection, signal-hook forbids it"),
            ));
        }
        let timer = Arc::new(
            sys::timerfd::TimerFd::new(
                sys::timerfd::ClockId::CLOCK_MONOTONIC,
                sys::timerfd::TimerFlags::empty(),
            )
            .map_err(std::io::Error::from)?,
        );
        let terminated = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let trigger_exited = Arc::new(AtomicBool::new(false));
        let (tx, rx) = crossbeam::channel::bounded(1 << 10);
        let signal_id = StallDetector::install_handler(tx, terminated.clone(), sig)?;
        let timer_handler = match StallDetector::install_trigger(
            terminated.clone(),
            timer.clone(),
            sig.into(),
            #[cfg(test)]
            trigger_exited.clone(),
        ) {
            Ok(handle) => handle,
            Err(err) => {
                terminated.store(true, Ordering::Release);
                signal_hook::low_level::unregister(signal_id);
                return Err(err);
            }
        };

        Ok(Self {
            timer,
            timer_handler: Some(timer_handler),
            stall_handler,
            id: executor_id,
            terminated,
            signal_id,
            rx,
            _not_send: PhantomData,
            #[cfg(test)]
            trigger_exited,
            #[cfg(test)]
            joined_at_unregister: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Installs the signal handler.
    ///
    /// Bails if the detector is shutting down, if we've gotten a signal from
    /// an unexpected thread (i.e., a signal targeting the process or another
    /// executor sharing the signal number), or if the frame channel is full.
    fn install_handler(
        tx: crossbeam::channel::Sender<backtrace::BacktraceFrame>,
        terminated: Arc<AtomicBool>,
        signal: u8,
    ) -> std::io::Result<signal_hook::SigId> {
        let exec_thread = thread::current().id();
        unsafe {
            let signal_id = signal_hook::low_level::register(signal.into(), move || {
                if terminated.load(Ordering::Acquire)
                    || thread::current().id() != exec_thread
                    || tx.is_full()
                {
                    return;
                }

                backtrace::trace_unsynchronized(|frame| {
                    tx.try_send(backtrace::BacktraceFrame::from(frame.clone()))
                        .is_ok()
                });
            })?;
            Ok(signal_id)
        }
    }

    fn install_trigger(
        terminated: Arc<AtomicBool>,
        timer: Arc<sys::timerfd::TimerFd>,
        signal: i32,
        #[cfg(test)] trigger_exited: Arc<AtomicBool>,
    ) -> std::io::Result<JoinHandle<()>> {
        struct SendWrapper(libc::pthread_t);
        unsafe impl Send for SendWrapper {}
        let tid = SendWrapper(nix::sys::pthread::pthread_self());
        thread::Builder::new().spawn(move || {
            #[cfg(test)]
            scopeguard::defer! {
                trigger_exited.store(true, Ordering::Release);
            }
            let tid = tid;
            while !terminated.load(Ordering::Acquire) && timer.wait().is_ok() {
                if terminated.load(Ordering::Acquire) {
                    return;
                }
                unsafe { nix::libc::pthread_kill(tid.0, signal) };
            }
        })
    }

    /// Forces a kernel-to-userspace transition on the current thread so any
    /// final unblocked signal queued by `timer_handler` just before exit is
    /// delivered while `signal_id` is still registered (and immediately ignored
    /// because `terminated` is already set).
    fn flush_pending_signals() {
        let mut pending = std::mem::MaybeUninit::<nix::libc::sigset_t>::zeroed();
        let _ = unsafe { nix::libc::sigpending(pending.as_mut_ptr()) };
    }

    pub(crate) fn enter_task_queue(
        self: &std::rc::Rc<Self>,
        queue_handle: TaskQueueHandle,
        queue_name: String,
        start: Instant,
        max_expected_runtime: Duration,
    ) -> Option<StallDetectorGuard> {
        self.stall_handler
            .threshold(queue_handle, max_expected_runtime)
            .map(|threshold| {
                StallDetectorGuard::new(
                    std::rc::Rc::clone(self),
                    queue_handle,
                    queue_name,
                    start,
                    max_expected_runtime.saturating_add(threshold),
                )
                .expect("Unable to create StallDetectorGuard, giving up")
            })
    }

    pub(crate) fn arm(&self, threshold: Duration) -> nix::Result<()> {
        self.timer.set(
            sys::timerfd::Expiration::OneShot(sys::time::TimeSpec::from(threshold)),
            sys::timerfd::TimerSetTimeFlags::empty(),
        )
    }

    pub(crate) fn disarm(&self) -> nix::Result<()> {
        self.timer.unset()
    }
}

/// Stops, wakes, and joins `timer_handler` before unregistering `signal_id` so
/// the trigger thread cannot send `pthread_kill` after the handler is removed.
impl Drop for StallDetector {
    fn drop(&mut self) {
        self.terminated.store(true, Ordering::Release);

        self.timer
            .set(
                sys::timerfd::Expiration::OneShot(sys::time::TimeSpec::from(Duration::from_nanos(
                    1,
                ))),
                sys::timerfd::TimerSetTimeFlags::TFD_TIMER_ABSTIME,
            )
            .expect("failed wake the timer for termination");

        if let Some(timer_handler) = self.timer_handler.take() {
            let _ = timer_handler.join();
        }

        Self::flush_pending_signals();
        #[cfg(test)]
        self.joined_at_unregister.store(
            self.timer_handler.is_none() && self.trigger_exited.load(Ordering::Acquire),
            Ordering::Release,
        );
        signal_hook::low_level::unregister(self.signal_id);
    }
}

/// A signal can land after its guard has dropped, so each guard discards frames
/// left from before it started and reports only a queue that ran over budget.
pub(crate) struct StallDetectorGuard {
    detector: std::rc::Rc<StallDetector>,
    queue_handle: TaskQueueHandle,
    queue_name: String,
    start: Instant,
    threshold: Duration,
}

impl StallDetectorGuard {
    fn new(
        detector: std::rc::Rc<StallDetector>,
        queue_handle: TaskQueueHandle,
        queue_name: String,
        start: Instant,
        threshold: Duration,
    ) -> nix::Result<Self> {
        while detector.rx.try_recv().is_ok() {}
        detector
            .arm(threshold)
            .expect("Unable to arm stall detector, giving up");
        Ok(Self {
            detector,
            queue_handle,
            queue_name,
            start,
            threshold,
        })
    }
}

impl Drop for StallDetectorGuard {
    fn drop(&mut self) {
        let _ = self.detector.disarm();

        let mut frames = vec![];
        while let Ok(frame) = self.detector.rx.try_recv() {
            frames.push(frame);
        }
        let mut strace = backtrace::Backtrace::from(frames);

        let elapsed = self.start.elapsed();
        if strace.frames().is_empty() || elapsed < self.threshold {
            return;
        }

        strace.resolve();
        self.detector.stall_handler.stall(StallDetection {
            executor: self.detector.id,
            queue_name: &self.queue_name,
            queue_handle: self.queue_handle,
            trace: strace,
            budget: self.threshold,
            overage: elapsed.saturating_sub(self.threshold),
        });
    }
}

#[cfg(test)]
mod test {
    use crate::{
        executor::{
            stall::{StallDetection, StallDetectionHandler, StallDetector},
            TaskQueueHandle,
        },
        timer::sleep,
        LocalExecutor, LocalExecutorBuilder,
    };
    use rusty_fork::rusty_fork_test;
    use std::{
        fs,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, RwLock,
        },
        thread,
        time::{Duration, Instant},
    };

    #[derive(Debug)]
    pub struct TestStallDetection {
        executor: usize,
    }

    #[derive(Debug)]
    struct InnerTestHandler {
        detections: Vec<TestStallDetection>,
    }

    #[derive(Clone, Debug)]
    struct TestHandler {
        inner: Arc<RwLock<InnerTestHandler>>,
        signal: u8,
    }

    impl TestHandler {
        fn new(signal: u8) -> Self {
            TestHandler {
                inner: Arc::new(RwLock::new(InnerTestHandler {
                    detections: Vec::new(),
                })),
                signal,
            }
        }
    }

    impl StallDetectionHandler for TestHandler {
        fn threshold(
            &self,
            _queue_handle: TaskQueueHandle,
            max_expected_runtime: Duration,
        ) -> Option<Duration> {
            Some(
                Duration::from_millis((max_expected_runtime.as_millis() as f64 * 0.1) as u64)
                    .max(Duration::from_millis(10)),
            )
        }

        fn signal(&self) -> u8 {
            self.signal
        }

        fn stall(&self, detection: StallDetection<'_>) {
            let mut inner = self.inner.write().unwrap();
            inner.detections.push(TestStallDetection {
                executor: detection.executor,
            });
        }
    }

    #[test]
    /// The sleeping stretches below trigger the stall detector because we
    /// go over budget; the 40ms one is under it (< 50ms of
    /// un-cooperativeness, no stall), the timer yields internally so it
    /// does not stall either; the last 100ms sleep triggers one more
    /// detection, and the final check makes sure nothing else was
    /// reported.
    fn executor_stall_detector() {
        let stall_handler = TestHandler::new(nix::libc::SIGUSR1 as u8);
        LocalExecutorBuilder::default()
            .detect_stalls(Some(Box::new(stall_handler.clone())))
            .preempt_timer(Duration::from_millis(50))
            .make()
            .unwrap()
            .run(async {
                thread::sleep(Duration::from_millis(100));

                let exec = crate::executor();
                assert!(stall_handler.inner.read().unwrap().detections.is_empty());

                exec.yield_task_queue_now().await;

                assert!(stall_handler
                    .inner
                    .write()
                    .unwrap()
                    .detections
                    .pop()
                    .is_some());

                thread::sleep(Duration::from_millis(40));

                exec.yield_task_queue_now().await;
                assert!(stall_handler.inner.read().unwrap().detections.is_empty());

                sleep(Duration::from_millis(100)).await;

                exec.yield_task_queue_now().await;

                assert!(stall_handler.inner.read().unwrap().detections.is_empty());

                thread::sleep(Duration::from_millis(100));

                exec.yield_task_queue_now().await;

                assert!(stall_handler
                    .inner
                    .write()
                    .unwrap()
                    .detections
                    .pop()
                    .is_some());

                exec.yield_task_queue_now().await;
                assert!(stall_handler.inner.read().unwrap().detections.is_empty());
            });
    }

    #[test]
    /// Each executor sleeps past the budget, which triggers the stall
    /// detector.
    fn stall_detector_correct_signal_handler() {
        let mut build_handlers: Vec<(TestHandler, LocalExecutorBuilder)> = Vec::with_capacity(10);
        for i in 1..11 {
            let handler = TestHandler::new(nix::libc::SIGUSR1 as u8);
            let tname = format!("exec{i}");
            let builder = LocalExecutorBuilder::default()
                .name(&tname)
                .detect_stalls(Some(Box::new(handler.clone())))
                .preempt_timer(Duration::from_millis(50));
            build_handlers.push((handler, builder));
        }
        let mut handles = Vec::with_capacity(10);
        for (handler, builder) in build_handlers {
            let join_handle = builder.spawn(move || async move {
                let exec = crate::executor();
                thread::sleep(Duration::from_millis(100));

                assert!(handler.inner.read().unwrap().detections.is_empty());

                exec.yield_task_queue_now().await;

                let detection = handler.inner.write().unwrap().detections.pop();
                assert!(detection.is_some());
                assert_eq!(detection.unwrap().executor, exec.id())
            });
            handles.push(join_handle.unwrap());
        }
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    /// Each executor sleeps past the budget, which triggers the stall
    /// detector.
    fn stall_detector_multiple_signals() {
        let signals = [
            nix::libc::SIGALRM as u8,
            nix::libc::SIGUSR1 as u8,
            nix::libc::SIGUSR2 as u8,
        ];
        let mut build_handlers: Vec<(TestHandler, LocalExecutorBuilder)> =
            Vec::with_capacity(signals.len());
        let mut handles = Vec::with_capacity(signals.len());
        for (i, signal) in signals.iter().enumerate() {
            let handler = TestHandler::new(*signal);
            let tname = format!("exec{i}");
            let builder = LocalExecutorBuilder::default()
                .name(&tname)
                .detect_stalls(Some(Box::new(handler.clone())))
                .preempt_timer(Duration::from_millis(50));
            build_handlers.push((handler, builder));
        }
        for (handler, builder) in build_handlers {
            let join_handle = builder.spawn(move || async move {
                let exec = crate::executor();
                thread::sleep(Duration::from_millis(100));

                assert!(handler.inner.read().unwrap().detections.is_empty());

                exec.yield_task_queue_now().await;

                let detection = handler.inner.write().unwrap().detections.pop();
                assert!(detection.is_some());
                assert_eq!(detection.unwrap().executor, exec.id())
            });
            handles.push(join_handle.unwrap());
        }
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    /// A late signal is not reported against a queue within its budget.
    fn late_signal_is_not_reported_against_a_queue_within_budget() {
        let stall_handler = TestHandler::new(nix::libc::SIGUSR1 as u8);
        LocalExecutorBuilder::default()
            .detect_stalls(Some(Box::new(stall_handler.clone())))
            .preempt_timer(Duration::from_millis(50))
            .make()
            .unwrap()
            .run(async {
                assert_eq!(unsafe { nix::libc::raise(nix::libc::SIGUSR1) }, 0);
                crate::executor().yield_task_queue_now().await;
                assert!(stall_handler.inner.read().unwrap().detections.is_empty());
            });
    }

    #[test]
    /// Frames from a signal outside any guard do not reach the next guard.
    fn guard_starts_without_frames_from_an_earlier_signal() {
        let handler = TestHandler::new(nix::libc::SIGUSR2 as u8);
        let detector = std::rc::Rc::new(StallDetector::new(0, Box::new(handler)).unwrap());
        assert_eq!(unsafe { nix::libc::raise(nix::libc::SIGUSR2) }, 0);
        assert!(!detector.rx.is_empty());

        let guard = detector
            .enter_task_queue(
                TaskQueueHandle::default(),
                "queue".into(),
                Instant::now(),
                Duration::from_secs(1),
            )
            .unwrap();
        assert!(detector.rx.is_empty());
        drop(guard);
    }

    /// Lightweight handler with a configurable threshold for rapid stress tests.
    #[derive(Clone, Debug)]
    struct FastTestHandler {
        signal: u8,
        threshold: Duration,
        detections: Arc<AtomicUsize>,
    }

    impl FastTestHandler {
        fn new(signal: u8, threshold: Duration) -> Self {
            Self {
                signal,
                threshold,
                detections: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl StallDetectionHandler for FastTestHandler {
        fn threshold(
            &self,
            _queue_handle: TaskQueueHandle,
            _max_expected_runtime: Duration,
        ) -> Option<Duration> {
            Some(self.threshold)
        }

        fn signal(&self) -> u8 {
            self.signal
        }

        fn stall(&self, _detection: StallDetection<'_>) {
            self.detections.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Counts this process's threads and timerfds.
    fn threads_and_timerfds() -> (usize, usize) {
        let threads = fs::read_dir("/proc/self/task").unwrap().count();
        let timerfds = fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
            .filter(|target| target == std::path::Path::new("anon_inode:[timerfd]"))
            .count();
        (threads, timerfds)
    }

    /// Polls `/proc/self/task` and `/proc/self/fd` until the process returns to
    /// `expected`, tolerating brief kernel reaping lag after `join()`.
    fn assert_threads_and_timerfds_return_to(expected: (usize, usize)) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let current = threads_and_timerfds();
            if current == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "leaked threads or timerfds: expected {expected:?}, got {current:?}"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    rusty_fork_test! {
        #![rusty_fork(timeout_ms = 60_000)]

        /// Thread and descriptor counts are process-wide, so this test forks.
        /// Signal 0 and signals above `SIGRTMAX` make `sigaction` fail.
        #[test]
        fn a_rejected_signal_leaves_no_trigger_thread_or_timerfd_behind() {
            let ex = LocalExecutor::default();
            let before = threads_and_timerfds();
            for signal in [0, 65, 200] {
                assert!(ex
                    .detect_stalls(Some(Box::new(TestHandler::new(signal))))
                    .is_err());
            }
            assert_eq!(threads_and_timerfds(), before);
        }

        /// signal-hook panics when asked to handle one of its forbidden
        /// signals, so the detector must refuse them first. The fork keeps
        /// the counts and the `SIGUSR1` handler installed afterwards out of
        /// the other tests.
        #[test]
        fn a_forbidden_signal_is_an_error_and_the_executor_still_works() {
            let ex = LocalExecutor::default();
            let before = threads_and_timerfds();
            for &signal in signal_hook::consts::FORBIDDEN {
                let err = std::io::Error::from(
                    ex.detect_stalls(Some(Box::new(TestHandler::new(signal as u8))))
                        .unwrap_err(),
                );
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
                assert!(err.to_string().contains(&format!("signal {signal} ")), "{err}");
            }
            assert_eq!(threads_and_timerfds(), before);
            ex.detect_stalls(Some(Box::new(TestHandler::new(nix::libc::SIGUSR1 as u8))))
                .unwrap();
            assert_eq!(ex.run(async { 1 + 1 }), 2);
        }

        /// Regression test for Bug 5: fails when `StallDetector::drop` calls
        /// `signal_hook::low_level::unregister` before stopping and joining
        /// `timer_handler`.
        ///
        /// Holding a `signal-hook` read guard in a helper thread's `SIGUSR2`
        /// handler pauses `unregister` mid-call (after removing `signal_id`
        /// from the registry, while spinning in `HalfLock::write_barrier`),
        /// letting the watcher verify that `timer_handler` has already stopped
        /// and exited before `unregister` is ever entered.
        #[test]
        fn drop_joins_trigger_thread_before_unregistering_signal() {
            let start_barrier = Arc::new(AtomicBool::new(false));
            let in_sigusr2 = Arc::new(AtomicBool::new(false));
            let release_sigusr2 = Arc::new(AtomicBool::new(false));
            let sigusr1_count = Arc::new(AtomicUsize::new(0));
            let start_watch = Arc::new(AtomicBool::new(false));

            let in_sigusr2_hook = in_sigusr2.clone();
            let release_sigusr2_hook = release_sigusr2.clone();
            let sigusr2_id = unsafe {
                signal_hook::low_level::register(nix::libc::SIGUSR2, move || {
                    in_sigusr2_hook.store(true, Ordering::Release);
                    while !release_sigusr2_hook.load(Ordering::Acquire) {
                        std::hint::spin_loop();
                    }
                })
                .unwrap()
            };

            let sigusr1_count_hook = sigusr1_count.clone();
            let sigusr1_id = unsafe {
                signal_hook::low_level::register(nix::libc::SIGUSR1, move || {
                    sigusr1_count_hook.fetch_add(1, Ordering::Release);
                })
                .unwrap()
            };

            let helper_ready = Arc::new(AtomicBool::new(false));
            let helper_ready_clone = helper_ready.clone();
            let start_barrier_clone = start_barrier.clone();
            let helper = thread::spawn(move || {
                helper_ready_clone.store(true, Ordering::Release);
                while !start_barrier_clone.load(Ordering::Acquire) {
                    thread::yield_now();
                }
                assert_eq!(unsafe { nix::libc::raise(nix::libc::SIGUSR2) }, 0);
            });

            while !helper_ready.load(Ordering::Acquire) {
                thread::yield_now();
            }

            let threads_before_detector = threads_and_timerfds().0;
            let detector =
                StallDetector::new(0, Box::new(TestHandler::new(nix::libc::SIGUSR1 as u8)))
                    .unwrap();
            let terminated = detector.terminated.clone();
            let joined_at_unregister = detector.joined_at_unregister.clone();
            let timer = detector.timer.clone();

            let watch_ready = Arc::new(AtomicBool::new(false));
            let watch_ready_clone = watch_ready.clone();
            let start_watch_clone = start_watch.clone();
            let release_sigusr2_watch = release_sigusr2.clone();
            let joined_at_unregister_watch = joined_at_unregister.clone();
            let expected_threads_after_join = threads_before_detector + 1;
            let watcher = thread::spawn(move || {
                watch_ready_clone.store(true, Ordering::Release);
                while !start_watch_clone.load(Ordering::Acquire) {
                    thread::yield_now();
                }

                let deadline = Instant::now() + Duration::from_secs(2);
                let mut stopped_before_unregister = false;
                while Instant::now() < deadline {
                    if terminated.load(Ordering::Acquire)
                        && joined_at_unregister_watch.load(Ordering::Acquire)
                        && threads_and_timerfds().0 == expected_threads_after_join
                    {
                        stopped_before_unregister = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }

                timer
                    .set(
                        nix::sys::timerfd::Expiration::OneShot(nix::sys::time::TimeSpec::from(
                            Duration::from_nanos(1),
                        )),
                        nix::sys::timerfd::TimerSetTimeFlags::TFD_TIMER_ABSTIME,
                    )
                    .unwrap();
                thread::sleep(Duration::from_millis(15));

                release_sigusr2_watch.store(true, Ordering::Release);
                stopped_before_unregister
            });

            while !watch_ready.load(Ordering::Acquire) {
                thread::yield_now();
            }
            assert_eq!(threads_and_timerfds().0, threads_before_detector + 2);

            start_barrier.store(true, Ordering::Release);
            while !in_sigusr2.load(Ordering::Acquire) {
                thread::yield_now();
            }

            start_watch.store(true, Ordering::Release);
            drop(detector);

            let stopped_before_unregister = watcher.join().unwrap();
            helper.join().unwrap();
            signal_hook::low_level::unregister(sigusr1_id);
            signal_hook::low_level::unregister(sigusr2_id);

            assert!(
                joined_at_unregister.load(Ordering::Acquire),
                "StallDetector::drop must complete timer_handler.join() before entering unregister()"
            );
            assert!(
                stopped_before_unregister,
                "StallDetector::drop must set terminated and join timer_handler before \
                 unregistering the signal"
            );
            assert_eq!(
                sigusr1_count.load(Ordering::Acquire),
                0,
                "timer_handler fired SIGUSR1 after StallDetector::drop entered unregister()"
            );
        }

        /// Drop-under-load stress test exercising rapid stall-trigger and
        /// `StallDetector::drop` cycles across disarmed, far-future, immediate,
        /// racing, and already-expired timer states, followed by concurrent
        /// multi-thread cycles sharing `SIGUSR1`.
        #[test]
        fn drop_under_load_never_hangs_or_fires_after_drop() {
            let before = threads_and_timerfds();
            let after_drop = Arc::new(AtomicBool::new(false));
            let post_drop_signals = Arc::new(AtomicUsize::new(0));

            let after_drop_hook = after_drop.clone();
            let post_drop_signals_hook = post_drop_signals.clone();
            let observer_id = unsafe {
                signal_hook::low_level::register(nix::libc::SIGUSR1, move || {
                    if after_drop_hook.load(Ordering::Acquire) {
                        post_drop_signals_hook.fetch_add(1, Ordering::Release);
                    }
                })
                .unwrap()
            };

            let start = Instant::now();
            for i in 0..240usize {
                let detector =
                    StallDetector::new(0, Box::new(TestHandler::new(nix::libc::SIGUSR1 as u8)))
                        .unwrap();
                match i % 6 {
                    0 => {}
                    1 => detector.arm(Duration::from_secs(3600)).unwrap(),
                    2 => detector.arm(Duration::from_nanos(1)).unwrap(),
                    3 => detector.arm(Duration::from_micros(10)).unwrap(),
                    4 => {
                        detector.arm(Duration::from_micros(50)).unwrap();
                        thread::yield_now();
                    }
                    _ => {
                        detector.arm(Duration::from_micros(10)).unwrap();
                        let wait_deadline = Instant::now() + Duration::from_secs(1);
                        while detector.rx.is_empty() && Instant::now() < wait_deadline {
                            thread::yield_now();
                        }
                    }
                }
                drop(detector);

                after_drop.store(true, Ordering::Release);
                StallDetector::flush_pending_signals();
                thread::yield_now();
                assert_eq!(
                    post_drop_signals.load(Ordering::Acquire),
                    0,
                    "received SIGUSR1 after StallDetector::drop returned (iter {i})"
                );
                after_drop.store(false, Ordering::Release);
            }

            signal_hook::low_level::unregister(observer_id);

            let mut handles = Vec::with_capacity(4);
            for worker in 0..4usize {
                handles.push(thread::spawn(move || {
                    for i in 0..60usize {
                        let detector = StallDetector::new(
                            worker,
                            Box::new(TestHandler::new(nix::libc::SIGUSR1 as u8)),
                        )
                        .unwrap();
                        match (i + worker) % 5 {
                            0 => {}
                            1 => detector.arm(Duration::from_secs(3600)).unwrap(),
                            2 => detector.arm(Duration::from_nanos(1)).unwrap(),
                            3 => {
                                detector.arm(Duration::from_micros(25)).unwrap();
                                thread::yield_now();
                            }
                            _ => {
                                detector.arm(Duration::from_micros(10)).unwrap();
                                let wait_deadline = Instant::now() + Duration::from_secs(1);
                                while detector.rx.is_empty() && Instant::now() < wait_deadline {
                                    thread::yield_now();
                                }
                            }
                        }
                        drop(detector);
                    }
                }));
            }
            for handle in handles {
                handle.join().unwrap();
            }

            assert!(
                start.elapsed() < Duration::from_secs(30),
                "drop stress took unexpectedly long: {:?}",
                start.elapsed()
            );
            assert_threads_and_timerfds_return_to(before);
        }

        /// End-to-end stress test toggling and dropping `StallDetector` on live
        /// `LocalExecutor`s sharing `SIGUSR1` while tasks actively trigger
        /// stall signals.
        #[test]
        fn executor_rapid_stall_and_drop_stress() {
            let before = threads_and_timerfds();
            let initial_total = Arc::new(AtomicUsize::new(0));
            let replacement_total = Arc::new(AtomicUsize::new(0));
            let mut handles = Vec::with_capacity(4);
            for worker in 0..4usize {
                let initial_total = initial_total.clone();
                let replacement_total = replacement_total.clone();
                handles.push(thread::spawn(move || {
                    for _ in 0..12usize {
                        let initial = FastTestHandler::new(
                            nix::libc::SIGUSR1 as u8,
                            Duration::from_millis(1),
                        );
                        let replacement = FastTestHandler::new(
                            nix::libc::SIGUSR1 as u8,
                            Duration::from_millis(1),
                        );
                        let initial_detections = initial.detections.clone();
                        let replacement_detections = replacement.detections.clone();
                        let ex = LocalExecutorBuilder::default()
                            .name(&format!("stall-drop-stress-{worker}"))
                            .detect_stalls(Some(Box::new(initial)))
                            .preempt_timer(Duration::from_millis(1))
                            .make()
                            .unwrap();
                        ex.run(async {
                            thread::sleep(Duration::from_millis(3));
                            ex.detect_stalls(Some(Box::new(replacement))).unwrap();
                            crate::executor().yield_task_queue_now().await;

                            thread::sleep(Duration::from_millis(3));
                            ex.detect_stalls(None).unwrap();
                            crate::executor().yield_task_queue_now().await;
                        });
                        initial_total.fetch_add(
                            initial_detections.load(Ordering::Relaxed),
                            Ordering::Relaxed,
                        );
                        replacement_total.fetch_add(
                            replacement_detections.load(Ordering::Relaxed),
                            Ordering::Relaxed,
                        );
                    }
                }));
            }
            for handle in handles {
                handle.join().unwrap();
            }
            assert!(
                initial_total.load(Ordering::Relaxed) > 0,
                "expected active stall triggers from initial detector during executor drop stress"
            );
            assert!(
                replacement_total.load(Ordering::Relaxed) > 0,
                "expected active stall triggers from replacement detector during executor drop \
                 stress"
            );
            assert_threads_and_timerfds_return_to(before);
        }
    }
}
