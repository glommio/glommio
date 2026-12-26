use crate::sys::source::NativePath;
use crate::{
    executor::bind_to_cpu_set,
    sys::{sync::AtomicBool, wake_all, InnerSource, SleepNotifier},
    PoolPlacement,
};
use ahash::AHashMap;
use alloc::rc::Rc;
use core::fmt::{Debug, Formatter};
use crossbeam::utils::CachePadded;
use flume::{Receiver, Sender};
use std::{
    cell::{Cell, RefCell},
    convert::{TryFrom, TryInto},
    future::Future,
    io,
    os::unix::prelude::*,
    pin::Pin,
    sync::{atomic::Ordering, Arc},
    thread::JoinHandle,
};
use tracing::warn;

/// So hard to copy/clone `io::Error`, plus need to send between threads. Best to
/// do all i64.
macro_rules! raw_syscall {
    ($fn:ident $args:tt) => {{
        let res = unsafe { libc::$fn $args };
        BlockingThreadResult::Syscall(if res == -1 {
            -std::io::Error::last_os_error().raw_os_error().unwrap() as i64
        } else {
            res as i64
        })
    }};
}

fn to_result(res: i64) -> io::Result<usize> {
    if res < 0 {
        Err(std::io::Error::from_raw_os_error(-res as i32))
    } else {
        Ok(res as usize)
    }
}

/// An operation for a pool thread.
///
/// The descriptor-taking operations own a duplicate of each descriptor, made
/// when they are queued. A queued operation outlives a cancelled future, and
/// the file can be closed meanwhile; by the time the pool runs it, the bare
/// number may name another file, which the operation would then truncate or
/// write into.
pub(super) enum BlockingThreadOp {
    Rename(NativePath, NativePath),
    Remove(NativePath),
    CreateDir(NativePath, libc::c_int),
    Truncate(OwnedFd, i64),
    CopyFileRange(OwnedFd, i64, OwnedFd, i64, usize),
    Fn(Box<dyn FnOnce() + Send + 'static>),
}

impl Debug for BlockingThreadOp {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        match self {
            BlockingThreadOp::Rename(from, to) => write!(f, "rename `{from:?}` -> `{to:?}`"),
            BlockingThreadOp::Remove(path) => write!(f, "remove `{path:?}`"),
            BlockingThreadOp::CreateDir(path, flags) => {
                write!(f, "create dir `{path:?}` (`{flags:b}`)")
            }
            BlockingThreadOp::Truncate(fd, to) => {
                write!(f, "truncate `{}` -> `{to}`", fd.as_raw_fd())
            }
            BlockingThreadOp::CopyFileRange(fd_in, off_in, fd_out, off_out, len) => write!(
                f,
                "copy_file_range `{}` @ `{off_in}` -> {} @ `{off_out}` for {len} bytes",
                fd_in.as_raw_fd(),
                fd_out.as_raw_fd()
            ),
            BlockingThreadOp::Fn(_) => write!(f, "user function"),
        }
    }
}

impl BlockingThreadOp {
    fn execute(self) -> BlockingThreadResult {
        match self {
            BlockingThreadOp::CreateDir(path, mode) => {
                raw_syscall!(mkdir(path.as_ptr(), mode as u32))
            }
            BlockingThreadOp::Rename(old, new) => {
                raw_syscall!(rename(old.as_ptr(), new.as_ptr()))
            }
            BlockingThreadOp::Remove(path) => {
                raw_syscall!(unlink(path.as_ptr()))
            }
            BlockingThreadOp::Truncate(fd, sz) => {
                raw_syscall!(ftruncate(fd.as_raw_fd(), sz))
            }
            BlockingThreadOp::CopyFileRange(fd_in, mut off_in, fd_out, mut off_out, len) => {
                raw_syscall!(copy_file_range(
                    fd_in.as_raw_fd(),
                    &mut off_in,
                    fd_out.as_raw_fd(),
                    &mut off_out,
                    len,
                    0
                ))
            }
            BlockingThreadOp::Fn(f) => {
                f();
                BlockingThreadResult::Fn
            }
        }
    }
}

#[derive(Debug)]
pub(super) enum BlockingThreadResult {
    Syscall(i64),
    Fn,
}

impl TryFrom<BlockingThreadResult> for std::io::Result<usize> {
    type Error = ();

    fn try_from(value: BlockingThreadResult) -> Result<Self, Self::Error> {
        match value {
            BlockingThreadResult::Syscall(x) => Ok(to_result(x)),
            BlockingThreadResult::Fn => Ok(Ok(0)),
        }
    }
}

#[derive(Debug)]
pub(super) struct BlockingThreadReq {
    op: BlockingThreadOp,
    latency_sensitive: bool,
    id: u64,
}

pub(super) struct BlockingThreadResp {
    id: u64,
    res: BlockingThreadResult,
}

#[derive(Debug)]
/// Clippy is unhappy with some of the fields on these enums never being read,
/// but they are certainly used, and read by debug
#[allow(dead_code)]
struct BlockingThread(JoinHandle<()>);

impl BlockingThread {
    /// Starts a pool worker.
    ///
    /// The worker leaves its loop when it cannot hand an answer back. The
    /// response channel's receiver lives in the pool, so a failed send means
    /// the executor has gone while this job was still running, which is how a
    /// worker's life ends rather than a failure: `flume` fails a send only
    /// once every receiver has dropped, and a full bounded channel blocks
    /// instead of failing. Panicking there used to take the process with it
    /// under `panic = "abort"`.
    ///
    /// The loop does not guard against an unwinding operation, because none
    /// can reach it. [`crate::executor::ExecutorProxy::spawn_blocking`]
    /// catches where the closure is built, and the syscall operations answer
    /// `EFAULT` rather than panicking. A guard here would have to assert
    /// unwind safety over the caller's closure a second time, to protect
    /// against something that cannot happen.
    pub(super) fn new(
        reactor_sleep_notifier: Arc<SleepNotifier>,
        rx: Arc<Receiver<BlockingThreadReq>>,
        tx: Arc<Sender<BlockingThreadResp>>,
        has_responses: Arc<CachePadded<AtomicBool>>,
        bindings: Option<impl IntoIterator<Item = usize> + Send + 'static>,
    ) -> Self {
        Self(std::thread::spawn(move || {
            if let Some(bindings) = bindings {
                bind_to_cpu_set(bindings).expect("failed to bind blocking thread");
            }
            while let Ok(el) = rx.recv() {
                let res = el.op.execute();
                let id = el.id;
                let resp = BlockingThreadResp { id, res };

                if tx.send(resp).is_err() {
                    warn!("blocking job {id} finished after its executor went away");
                    break;
                }
                has_responses.swap(true, Ordering::SeqCst);
                reactor_sleep_notifier.notify(el.latency_sensitive);
            }
        }))
    }
}

type Sources = Rc<RefCell<AHashMap<u64, Pin<Rc<RefCell<InnerSource>>>>>>;

/// Takes a request's source back out of the table if the request's future is
/// dropped before the request is sent, since no response will ever do it.
struct Unsent {
    sources: Sources,
    id: Option<u64>,
}

impl Unsent {
    /// The request reached the pool, so its response removes the source.
    fn sent(mut self) {
        self.id = None;
    }
}

impl Drop for Unsent {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let source = self.sources.borrow_mut().remove(&id);
            drop(source);
        }
    }
}

#[derive(Debug)]
pub(crate) struct BlockingThreadPool {
    tx: Rc<Sender<BlockingThreadReq>>,
    rx: Receiver<BlockingThreadResp>,
    has_responses: Arc<CachePadded<AtomicBool>>,
    sources: Sources,
    requests: Cell<u64>,
    _threads: Vec<BlockingThread>,
}

impl BlockingThreadPool {
    /// Creates a pool of blocking worker threads bound according to `placement`
    /// and wired to wake the owning executor through `sleep_notifier`.
    pub(crate) fn new(
        placement: PoolPlacement,
        sleep_notifier: Arc<SleepNotifier>,
    ) -> crate::Result<Self, ()> {
        let (in_tx, in_rx) = flume::bounded(4 << 10);
        let (out_tx, out_rx) = flume::bounded(4 << 10);
        let in_rx = Arc::new(in_rx);
        let out_tx = Arc::new(out_tx);
        let has_responses = Arc::new(CachePadded::new(AtomicBool::new(false)));

        let thread_count = placement.executor_count();
        let mut placements = placement.generate_cpu_set()?;
        let mut threads = Vec::with_capacity(thread_count);
        for _ in 0..thread_count {
            let bindings = placements.next().cpu_binding();
            threads.push(BlockingThread::new(
                sleep_notifier.clone(),
                in_rx.clone(),
                out_tx.clone(),
                has_responses.clone(),
                bindings,
            ));
        }

        Ok(Self {
            _threads: threads,
            tx: Rc::new(in_tx),
            rx: out_rx,
            has_responses,
            sources: Default::default(),
            requests: Cell::new(0),
        })
    }

    pub(super) fn push(
        &self,
        op: BlockingThreadOp,
        source: Pin<Rc<RefCell<InnerSource>>>,
    ) -> impl Future<Output = ()> {
        let id = self.requests.get();
        self.requests.set(id.overflowing_add(1).0);
        let req = BlockingThreadReq {
            op,
            id,
            latency_sensitive: source.borrow().latency_sensitive,
        };
        assert!(self.sources.borrow_mut().insert(id, source).is_none());
        let unsent = Unsent {
            sources: self.sources.clone(),
            id: Some(id),
        };
        let tx = self.tx.clone();

        async move {
            tx.send_async(req)
                .await
                .expect("failed to enqueue blocking operation");
            unsent.sent();
        }
    }

    /// A response can arrive for a source that is gone: dropping a send that
    /// was still pending does not withdraw a request the pool has already
    /// taken, but [`Unsent`] withdraws the source.
    ///
    /// Neither the table nor the source is borrowed while its waiters are
    /// woken, so a waker that polls its future on the spot can read the
    /// result.
    ///
    /// Note on Dekker ordering: this fast-path `load(Ordering::Acquire)` is
    /// Dekker-sound only because [`SleepNotifier::sleep_unless_woken`] stores
    /// `should_notify = true` followed by `fence(Ordering::SeqCst)` before
    /// invoking `flush()`.
    #[inline]
    pub(super) fn flush(&self) -> usize {
        if !self.has_responses.load(Ordering::Acquire) {
            return 0;
        }
        self.flush_slow()
    }

    #[inline(never)]
    fn flush_slow(&self) -> usize {
        self.has_responses.swap(false, Ordering::SeqCst);
        let _restore_on_unwind = scopeguard::guard_on_unwind((), |()| {
            if !self.rx.is_empty() {
                self.has_responses.swap(true, Ordering::SeqCst);
            }
        });
        let mut woke = 0;
        for x in self.rx.try_iter() {
            let id = x.id;
            let res = x.res;

            let Some(src) = self.sources.borrow_mut().remove(&id) else {
                continue;
            };
            let waiters = {
                let mut inner_source = src.borrow_mut();
                inner_source.wakers.result.replace(
                    res.try_into()
                        .expect("not a valid blocking operation's result"),
                );
                inner_source.wakers.take_waiters()
            };
            wake_all(waiters);

            woke += 1;
        }
        woke
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        sys::{self, Source, SourceType},
        IoRequirements,
    };
    use rusty_fork::rusty_fork_test;
    use std::time::{Duration, Instant};

    fn pool() -> BlockingThreadPool {
        let notifier = sys::new_sleep_notifier().unwrap();
        BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier).unwrap()
    }

    fn source() -> Source {
        Source::new(
            IoRequirements::default(),
            -1,
            SourceType::BlockingFn,
            None,
            None,
        )
    }

    fn wait_for_response(pool: &BlockingThreadPool) {
        let start = Instant::now();
        while !pool.has_responses.load(Ordering::Acquire) {
            assert!(start.elapsed() < Duration::from_secs(10), "no response");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A sent request keeps its source until the response arrives.
    #[test]
    fn sent_request_is_answered() {
        let pool = pool();
        let source = source();
        futures_lite::future::block_on(
            pool.push(BlockingThreadOp::Fn(Box::new(|| {})), source.inner.clone()),
        );
        wait_for_response(&pool);
        assert_eq!(1, pool.flush());
        assert!(source.inner.borrow().wakers.result.is_some());
    }

    /// A request dropped before it is sent never gets a response, so nothing
    /// else would take its source out of the table.
    #[test]
    fn unsent_request_leaves_no_source_behind() {
        let pool = pool();
        let source = source();
        drop(pool.push(BlockingThreadOp::Fn(Box::new(|| {})), source.inner.clone()));
        assert!(pool.sources.borrow().is_empty());
    }

    /// A dropped send the pool had already taken still gets a response,
    /// after its source is gone.
    #[test]
    fn response_without_a_source_is_ignored() {
        let pool = pool();
        let source = source();
        futures_lite::future::block_on(
            pool.push(BlockingThreadOp::Fn(Box::new(|| {})), source.inner.clone()),
        );
        pool.sources.borrow_mut().clear();

        wait_for_response(&pool);
        assert_eq!(0, pool.flush());
    }

    rusty_fork_test! {
        /// A waker that polls its future on the spot when the response
        /// arrives reads the result and pushes the next request into the
        /// pool, so neither the source nor the pool's table may be borrowed
        /// while it wakes. The push here is the pool's own; a blocking call
        /// made through the reactor also creates a source, which needs an
        /// executing task queue, and there is none during the reactor's
        /// pass. Forked, since a waker woken under the source's borrow
        /// aborted the process.
        #[test]
        fn a_waiter_polled_inside_its_wake_reads_the_result_and_pushes_again() {
            let pool = Rc::new(pool());
            let first = source();
            futures_lite::future::block_on(
                pool.push(BlockingThreadOp::Fn(Box::new(|| {})), first.inner.clone()),
            );
            let done = Rc::new(Cell::new(false));
            crate::test_utils::poll_on_wake(crate::enclose! { (pool, done) async move {
                std::future::poll_fn(|cx| match first.result() {
                    Some(_) => std::task::Poll::Ready(()),
                    None => {
                        first.add_waiter_single(cx.waker());
                        std::task::Poll::Pending
                    }
                })
                .await;
                drop(first);
                let second = source();
                pool.push(BlockingThreadOp::Fn(Box::new(|| {})), second.inner.clone())
                    .await;
                done.set(true);
            }});
            assert!(!done.get());

            wait_for_response(&pool);
            assert!(pool.flush() >= 1);
            assert!(done.get(), "the woken waiter did not get to push again");
        }
    }

    /// If unwinding escapes `flush_slow` while responses remain in `self.rx`,
    /// the unwind guard must restore `has_responses` so the next `flush()`
    /// drains them instead of stranding them behind a cleared flag.
    #[test]
    fn flush_slow_restores_flag_on_unwind_with_remaining_responses() {
        use std::sync::atomic::AtomicUsize;
        use std::task::{RawWaker, RawWakerVTable, Wake, Waker};

        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("unwind past wake! in flush_slow");
            }
        }

        /// Builds a waker whose `wake` panics with `PanicOnDrop` so `wake!`
        /// catches the panic and drops the payload outside `catch_unwind`,
        /// unwinding through `flush_slow`.
        ///
        /// Soundness: the `RawWaker` carries a null data pointer that none of
        /// the vtable callbacks ever dereference, and `VTABLE` is `'static`.
        fn unwinding_waker() -> Waker {
            unsafe fn clone(p: *const ()) -> RawWaker {
                RawWaker::new(p, &VTABLE)
            }
            unsafe fn wake(_: *const ()) {
                std::panic::panic_any(PanicOnDrop);
            }
            unsafe fn noop(_: *const ()) {}
            static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake, noop);
            unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
        }

        struct CountingWaker(AtomicUsize);
        impl Wake for CountingWaker {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let pool = pool();
        let src1 = source();
        let src2 = source();
        src1.add_waiter_single(&unwinding_waker());
        let counter = Arc::new(CountingWaker(AtomicUsize::new(0)));
        src2.add_waiter_single(&Waker::from(counter.clone()));

        futures_lite::future::block_on(
            pool.push(BlockingThreadOp::Fn(Box::new(|| {})), src1.inner.clone()),
        );
        futures_lite::future::block_on(
            pool.push(BlockingThreadOp::Fn(Box::new(|| {})), src2.inner.clone()),
        );

        let start = Instant::now();
        while pool.rx.len() < 2 {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "responses missing"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pool.flush()));
        assert!(
            res.is_err(),
            "expected unwind past wake! from first response"
        );
        assert!(
            pool.has_responses.load(Ordering::Acquire),
            "unwind guard must restore has_responses when rx is still non-empty"
        );
        assert_eq!(pool.flush(), 1);
        assert_eq!(counter.0.load(Ordering::SeqCst), 1);
    }
}
