//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Asynchronous socket address resolution backed by a lazy, bounded DNS
//! worker pool so hostname lookups never block the executor thread or starve
//! the executor's blocking thread pool.

use crate::Result;
use flume::{Receiver, RecvTimeoutError, Sender, TryRecvError, TrySendError};
use smallvec::SmallVec;
use std::{
    future::Future,
    io,
    iter::FusedIterator,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Poll, Waker},
    time::Duration,
};

/// Maximum number of queued DNS lookups before callers asynchronously apply
/// backpressure waiting for queue capacity.
const DNS_QUEUE_CAPACITY: usize = 1024;

/// How long an idle DNS worker waits for another lookup before exiting.
const DNS_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(not(miri))]
static INITIAL_AFFINITY: OnceLock<Option<nix::sched::CpuSet>> = OnceLock::new();

/// Captures the process's CPU affinity mask before an executor thread pins
/// itself, so lazily spawned DNS worker threads can reset their affinity off
/// pinned executor cores.
pub(crate) fn record_initial_affinity() {
    #[cfg(not(miri))]
    {
        let _ = INITIAL_AFFINITY
            .get_or_init(|| nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(0)).ok());
    }
}

#[cfg(not(miri))]
fn reset_worker_affinity() {
    if let Some(Some(cpuset)) = INITIAL_AFFINITY.get() {
        let _ = nix::sched::sched_setaffinity(nix::unistd::Pid::from_raw(0), cpuset);
    }
}

#[cfg(miri)]
fn reset_worker_affinity() {}

#[cfg(test)]
pub(crate) type TestResolver = Arc<dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

#[cfg(test)]
thread_local! {
    static TEST_RESOLVER: std::cell::RefCell<Option<TestResolver>> =
        const { std::cell::RefCell::new(None) };
}

/// Restores the previous thread-local test resolver when dropped.
#[cfg(test)]
pub(crate) struct TestResolverGuard {
    prev: Option<TestResolver>,
}

#[cfg(test)]
impl Drop for TestResolverGuard {
    fn drop(&mut self) {
        TEST_RESOLVER.with(|cell| {
            *cell.borrow_mut() = self.prev.take();
        });
    }
}

/// Installs a scoped test resolver captured by DNS lookups started on the
/// current thread and executed on the DNS worker pool.
#[cfg(test)]
pub(crate) fn set_test_resolver<F>(f: F) -> TestResolverGuard
where
    F: Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync + 'static,
{
    let prev = TEST_RESOLVER.with(|cell| cell.borrow_mut().replace(Arc::new(f)));
    TestResolverGuard { prev }
}

struct DnsSlotState {
    result: Option<io::Result<Vec<SocketAddr>>>,
    waker: Option<Waker>,
    cancelled: bool,
}

struct DnsSlot {
    state: Mutex<DnsSlotState>,
}

impl DnsSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(DnsSlotState {
                result: None,
                waker: None,
                cancelled: false,
            }),
        })
    }

    /// Marks the lookup cancelled and drops any stored waker or result outside
    /// the mutex on the caller's thread.
    fn cancel(&self) {
        let (waker, result) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.cancelled = true;
            (state.waker.take(), state.result.take())
        };
        drop(waker);
        drop(result);
    }
}

/// RAII guard tracking an unresolved [`DnsJob`] in [`PoolCounts::in_flight`].
///
/// Decrements `in_flight` on every exit path: normal completion, cancellation
/// before execution, drop while waiting in [`ResolveState::Enqueue`], or
/// worker spawn failure before enqueuing.
struct InFlightGuard {
    pool: Arc<DnsPoolInner>,
}

impl InFlightGuard {
    fn acquire(pool: &Arc<DnsPoolInner>) -> Self {
        let mut counts = pool.counts.lock().unwrap_or_else(|e| e.into_inner());
        counts.in_flight += 1;
        drop(counts);
        Self {
            pool: Arc::clone(pool),
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut counts = self.pool.counts.lock().unwrap_or_else(|e| e.into_inner());
        counts.in_flight -= 1;
    }
}

struct DnsJob {
    host: String,
    port: u16,
    slot: Arc<DnsSlot>,
    in_flight: InFlightGuard,
    #[cfg(test)]
    resolver: Option<TestResolver>,
}

impl DnsJob {
    fn execute(self) {
        let DnsJob {
            host,
            port,
            slot,
            in_flight,
            #[cfg(test)]
            resolver,
        } = self;

        {
            let state = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.cancelled {
                drop(state);
                drop(in_flight);
                return;
            }
        }

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            #[cfg(test)]
            if let Some(resolver) = resolver {
                return resolver(&host, port);
            }
            std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port))
                .map(|iter| iter.collect::<Vec<SocketAddr>>())
        }))
        .unwrap_or_else(|_| Err(io::Error::other("DNS resolver panicked")));

        let (waker, dropped_outcome) = {
            let mut state = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.cancelled {
                (None, Some(outcome))
            } else {
                state.result = Some(outcome);
                (state.waker.take(), None)
            }
        };
        drop(dropped_outcome);
        drop(in_flight);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

struct PoolCounts {
    total_threads: usize,
    in_flight: usize,
}

enum WorkerNext {
    Job(DnsJob),
    Continue,
    Exit,
}

struct DnsPoolInner {
    tx: Sender<DnsJob>,
    rx: Receiver<DnsJob>,
    counts: Mutex<PoolCounts>,
    max_threads: usize,
    idle_timeout: Duration,
}

pub(crate) struct DnsPool {
    inner: Arc<DnsPoolInner>,
}

static GLOBAL_DNS_POOL: OnceLock<DnsPool> = OnceLock::new();

impl DnsPool {
    fn global() -> &'static Self {
        GLOBAL_DNS_POOL.get_or_init(|| {
            let max_threads = std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(4)
                .clamp(4, 16);
            Self::with_config(max_threads, DNS_QUEUE_CAPACITY, DNS_IDLE_TIMEOUT)
        })
    }

    fn with_config(max_threads: usize, queue_capacity: usize, idle_timeout: Duration) -> Self {
        let (tx, rx) = flume::bounded(queue_capacity);
        Self {
            inner: Arc::new(DnsPoolInner {
                tx,
                rx,
                counts: Mutex::new(PoolCounts {
                    total_threads: 0,
                    in_flight: 0,
                }),
                max_threads: max_threads.max(1),
                idle_timeout,
            }),
        }
    }

    /// Spawns a detached DNS worker whenever `in_flight` exceeds the current
    /// worker count and the pool is below `max_threads`.
    ///
    /// Because callers acquire [`InFlightGuard`] (incrementing `in_flight`)
    /// *before* calling `ensure_worker()`, back-to-back concurrent submissions
    /// on a warm pool immediately scale up without waiting for parked workers
    /// to wake, and an exiting worker seeing `total_threads <= in_flight`
    /// stays alive instead of stranding a job.
    fn ensure_worker(&self) -> io::Result<()> {
        let should_spawn = {
            let mut counts = self.inner.counts.lock().unwrap_or_else(|e| e.into_inner());
            if counts.in_flight > counts.total_threads
                && counts.total_threads < self.inner.max_threads
            {
                counts.total_threads += 1;
                true
            } else {
                false
            }
        };

        if !should_spawn {
            return Ok(());
        }

        let inner = Arc::clone(&self.inner);
        match std::thread::Builder::new()
            .name("glommio-dns".into())
            .spawn(move || Self::worker_loop(inner))
        {
            Ok(_handle) => Ok(()),
            Err(err) => {
                let alive = {
                    let mut counts = self.inner.counts.lock().unwrap_or_else(|e| e.into_inner());
                    counts.total_threads -= 1;
                    counts.total_threads
                };
                if alive == 0 {
                    Err(err)
                } else {
                    Ok(())
                }
            }
        }
    }

    fn worker_loop(inner: Arc<DnsPoolInner>) {
        reset_worker_affinity();

        let exit_guard = scopeguard::guard(Arc::clone(&inner), |inner| {
            let mut counts = inner.counts.lock().unwrap_or_else(|e| e.into_inner());
            counts.total_threads -= 1;
        });

        loop {
            let received = inner.rx.recv_timeout(inner.idle_timeout);

            let next = match received {
                Ok(job) => WorkerNext::Job(job),
                Err(RecvTimeoutError::Timeout) => {
                    let mut counts = inner.counts.lock().unwrap_or_else(|e| e.into_inner());
                    match inner.rx.try_recv() {
                        Ok(job) => WorkerNext::Job(job),
                        Err(TryRecvError::Empty) if counts.total_threads <= counts.in_flight => {
                            WorkerNext::Continue
                        }
                        Err(TryRecvError::Empty | TryRecvError::Disconnected) => {
                            counts.total_threads -= 1;
                            WorkerNext::Exit
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let mut counts = inner.counts.lock().unwrap_or_else(|e| e.into_inner());
                    counts.total_threads -= 1;
                    WorkerNext::Exit
                }
            };

            match next {
                WorkerNext::Job(job) => job.execute(),
                WorkerNext::Continue => {}
                WorkerNext::Exit => {
                    let _ = scopeguard::ScopeGuard::into_inner(exit_guard);
                    return;
                }
            }
        }
    }

    fn resolve(&self, host: String, port: u16) -> ResolveFuture {
        let slot = DnsSlot::new();
        let in_flight = InFlightGuard::acquire(&self.inner);
        let job = DnsJob {
            host,
            port,
            slot: Arc::clone(&slot),
            in_flight,
            #[cfg(test)]
            resolver: TEST_RESOLVER.with(|cell| cell.borrow().clone()),
        };

        if let Err(err) = self.ensure_worker() {
            slot.cancel();
            drop(job);
            return ResolveFuture::ready_err(err);
        }

        match self.inner.tx.try_send(job) {
            Ok(()) => ResolveFuture {
                state: ResolveState::Wait { slot },
            },
            Err(TrySendError::Full(job)) => {
                let pool = DnsPool {
                    inner: Arc::clone(&self.inner),
                };
                let send = self.inner.tx.clone().into_send_async(job);
                ResolveFuture {
                    state: ResolveState::Enqueue { pool, send, slot },
                }
            }
            Err(TrySendError::Disconnected(job)) => {
                slot.cancel();
                drop(job);
                ResolveFuture::ready_err(io::Error::other("DNS resolver pool disconnected"))
            }
        }
    }

    #[cfg(test)]
    fn total_threads(&self) -> usize {
        self.inner
            .counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_threads
    }

    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.inner
            .counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight
    }
}

/// Resolved socket addresses returned by [`lookup_host`] and consumed by
/// [`crate::net::TcpStream::connect`].
///
/// Uses inline representations for empty, single, and small slice inputs so
/// IP literals and small address slices perform zero heap allocations.
#[derive(Debug)]
#[doc(hidden)]
pub enum ResolvedAddrs {
    Empty,
    One(Option<SocketAddr>),
    Small(smallvec::IntoIter<[SocketAddr; 4]>),
    Many(std::vec::IntoIter<SocketAddr>),
}

/// Classification used by TCP connect paths to bypass multi-address racing
/// completely when resolution yields zero or one address.
pub(crate) enum SingleOrMany {
    Empty,
    One(SocketAddr),
    Many(SmallVec<[SocketAddr; 4]>),
}

impl ResolvedAddrs {
    pub(crate) fn from_slice(addrs: &[SocketAddr]) -> Self {
        match addrs {
            [] => Self::Empty,
            [one] => Self::One(Some(*one)),
            slice if slice.len() <= 4 => Self::Small(SmallVec::from_slice(slice).into_iter()),
            slice => Self::Many(Vec::from(slice).into_iter()),
        }
    }

    pub(crate) fn from_vec(mut addrs: Vec<SocketAddr>) -> Self {
        match addrs.len() {
            0 => Self::Empty,
            1 => Self::One(addrs.pop()),
            _ => Self::Many(addrs.into_iter()),
        }
    }

    pub(crate) fn into_single_or_many(self) -> SingleOrMany {
        match self {
            Self::Empty => SingleOrMany::Empty,
            Self::One(Some(addr)) => SingleOrMany::One(addr),
            Self::One(None) => SingleOrMany::Empty,
            Self::Small(mut iter) => match iter.len() {
                0 => SingleOrMany::Empty,
                1 => SingleOrMany::One(iter.next().unwrap()),
                _ => SingleOrMany::Many(iter.collect()),
            },
            Self::Many(mut iter) => match iter.len() {
                0 => SingleOrMany::Empty,
                1 => SingleOrMany::One(iter.next().unwrap()),
                _ => SingleOrMany::Many(iter.collect()),
            },
        }
    }
}

impl Iterator for ResolvedAddrs {
    type Item = SocketAddr;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::One(opt) => opt.take(),
            Self::Small(iter) => iter.next(),
            Self::Many(iter) => iter.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Empty => (0, Some(0)),
            Self::One(opt) => {
                let len = usize::from(opt.is_some());
                (len, Some(len))
            }
            Self::Small(iter) => iter.size_hint(),
            Self::Many(iter) => iter.size_hint(),
        }
    }
}

impl ExactSizeIterator for ResolvedAddrs {}

impl DoubleEndedIterator for ResolvedAddrs {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::One(opt) => opt.take(),
            Self::Small(iter) => iter.next_back(),
            Self::Many(iter) => iter.next_back(),
        }
    }
}

impl FusedIterator for ResolvedAddrs {}

enum ResolveState {
    Ready(Option<io::Result<ResolvedAddrs>>),
    Enqueue {
        pool: DnsPool,
        send: flume::r#async::SendFut<'static, DnsJob>,
        slot: Arc<DnsSlot>,
    },
    Wait {
        slot: Arc<DnsSlot>,
    },
    Done,
}

/// Future returned internally by [`ToSocketAddrs`] resolution.
#[doc(hidden)]
pub struct ResolveFuture {
    state: ResolveState,
}

impl std::fmt::Debug for ResolveFuture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolveFuture").finish_non_exhaustive()
    }
}

impl ResolveFuture {
    fn ready_ok(addrs: ResolvedAddrs) -> Self {
        Self {
            state: ResolveState::Ready(Some(Ok(addrs))),
        }
    }

    fn ready_one(addr: SocketAddr) -> Self {
        Self::ready_ok(ResolvedAddrs::One(Some(addr)))
    }

    fn ready_err(err: io::Error) -> Self {
        Self {
            state: ResolveState::Ready(Some(Err(err))),
        }
    }

    /// Synchronously resolves `"host:port"` when it is an IPv4/IPv6 literal,
    /// rejects malformed syntax, portless IPv6 strings, or interior NUL bytes
    /// immediately, unbrackets scoped IPv6 literals (such as
    /// `"[fe80::1%lo]:8080"`), and otherwise offloads hostname lookup to the
    /// DNS worker pool.
    fn resolve_str(s: &str) -> Self {
        Self::resolve_str_with(s, DnsPool::global)
    }

    #[cfg(test)]
    fn resolve_str_on(pool: &DnsPool, s: &str) -> Self {
        Self::resolve_str_with(s, || pool)
    }

    fn resolve_str_with<'a>(s: &str, pool: impl FnOnce() -> &'a DnsPool) -> Self {
        if let Ok(addr) = s.parse::<SocketAddr>() {
            return Self::ready_one(addr);
        }
        let Some((host, port_str)) = s.rsplit_once(':') else {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid socket address",
            ));
        };
        let Ok(port) = port_str.parse::<u16>() else {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid port value",
            ));
        };
        if host.starts_with('[') || host.ends_with(']') {
            let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) else {
                return Self::ready_err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid socket address",
                ));
            };
            if inner.contains('[') || inner.contains(']') {
                return Self::ready_err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid socket address",
                ));
            }
            let addr_part = match inner.split_once('%') {
                Some((addr, zone)) => {
                    if zone.is_empty() || zone.contains('%') {
                        return Self::ready_err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "invalid socket address",
                        ));
                    }
                    addr
                }
                None => inner,
            };
            if addr_part.parse::<Ipv6Addr>().is_err() {
                return Self::ready_err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid socket address",
                ));
            }
            return Self::resolve_host_port_with(inner, port, pool);
        }
        if host.is_empty() || host.contains(':') {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid socket address",
            ));
        }
        Self::resolve_host_port_with(host, port, pool)
    }

    /// Synchronously resolves `(host, port)` when `host` is an IPv4/IPv6
    /// literal, rejects interior NUL bytes immediately, and otherwise
    /// offloads hostname lookup to the DNS worker pool.
    fn resolve_host_port(host: &str, port: u16) -> Self {
        Self::resolve_host_port_with(host, port, DnsPool::global)
    }

    fn resolve_host_port_with<'a>(
        host: &str,
        port: u16,
        pool: impl FnOnce() -> &'a DnsPool,
    ) -> Self {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Self::ready_one(SocketAddr::new(ip, port));
        }
        if host.contains('\0') {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hostname contains interior NUL byte",
            ));
        }
        pool().resolve(host.to_owned(), port)
    }
}

impl Future for ResolveFuture {
    type Output = io::Result<ResolvedAddrs>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        loop {
            match &mut this.state {
                ResolveState::Ready(opt) => {
                    let out = opt.take().expect("ResolveFuture polled after completion");
                    this.state = ResolveState::Done;
                    return Poll::Ready(out);
                }
                ResolveState::Enqueue { send, .. } => match Pin::new(send).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(())) => {
                        let ResolveState::Enqueue { pool, slot, .. } =
                            std::mem::replace(&mut this.state, ResolveState::Done)
                        else {
                            unreachable!();
                        };
                        if let Err(err) = pool.ensure_worker() {
                            slot.cancel();
                            return Poll::Ready(Err(err));
                        }
                        this.state = ResolveState::Wait { slot };
                    }
                    Poll::Ready(Err(_)) => {
                        this.state = ResolveState::Done;
                        return Poll::Ready(Err(io::Error::other(
                            "DNS resolver pool disconnected",
                        )));
                    }
                },
                ResolveState::Wait { slot } => {
                    let (result, old_waker) = {
                        let mut state = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(res) = state.result.take() {
                            (Some(res), None)
                        } else {
                            let old = if state
                                .waker
                                .as_ref()
                                .is_none_or(|existing| !existing.will_wake(cx.waker()))
                            {
                                state.waker.replace(cx.waker().clone())
                            } else {
                                None
                            };
                            (None, old)
                        }
                    };
                    drop(old_waker);
                    match result {
                        Some(res) => {
                            this.state = ResolveState::Done;
                            return Poll::Ready(res.map(ResolvedAddrs::from_vec));
                        }
                        None => return Poll::Pending,
                    }
                }
                ResolveState::Done => panic!("ResolveFuture polled after completion"),
            }
        }
    }
}

impl Drop for ResolveFuture {
    fn drop(&mut self) {
        match &self.state {
            ResolveState::Enqueue { slot, .. } | ResolveState::Wait { slot } => {
                slot.cancel();
            }
            ResolveState::Ready(_) | ResolveState::Done => {}
        }
    }
}

pub(crate) mod sealed {
    //! Private sealing trait backing [`super::ToSocketAddrs`].

    use super::ResolveFuture;

    #[doc(hidden)]
    pub trait Sealed {
        fn resolve(&self) -> ResolveFuture;
    }
}

/// Converts or resolves a value asynchronously into one or more [`SocketAddr`]
/// values without blocking the executor thread.
///
/// This is the asynchronous counterpart to [`std::net::ToSocketAddrs`].
/// Concrete socket addresses, `(IpAddr, u16)` tuples, address slices, and
/// string IPv4/IPv6 literals (such as `"127.0.0.1:8080"` or `"[::1]:8080"`)
/// resolve synchronously with zero heap allocation and without touching any
/// background threads. Hostnames (such as `"example.com:443"` or
/// `("localhost", 8080)`) are resolved off-core on a lazily initialized,
/// bounded DNS worker pool.
///
/// This trait is sealed and cannot be implemented outside `glommio`.
pub trait ToSocketAddrs: sealed::Sealed {}

impl<T: ToSocketAddrs + ?Sized> ToSocketAddrs for &T {}

impl<T: sealed::Sealed + ?Sized> sealed::Sealed for &T {
    fn resolve(&self) -> ResolveFuture {
        (**self).resolve()
    }
}

impl ToSocketAddrs for SocketAddr {}

impl sealed::Sealed for SocketAddr {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(*self)
    }
}

impl ToSocketAddrs for SocketAddrV4 {}

impl sealed::Sealed for SocketAddrV4 {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(SocketAddr::V4(*self))
    }
}

impl ToSocketAddrs for SocketAddrV6 {}

impl sealed::Sealed for SocketAddrV6 {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(SocketAddr::V6(*self))
    }
}

impl ToSocketAddrs for (IpAddr, u16) {}

impl sealed::Sealed for (IpAddr, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(SocketAddr::new(self.0, self.1))
    }
}

impl ToSocketAddrs for (Ipv4Addr, u16) {}

impl sealed::Sealed for (Ipv4Addr, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(SocketAddr::V4(SocketAddrV4::new(self.0, self.1)))
    }
}

impl ToSocketAddrs for (Ipv6Addr, u16) {}

impl sealed::Sealed for (Ipv6Addr, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(SocketAddr::V6(SocketAddrV6::new(self.0, self.1, 0, 0)))
    }
}

impl ToSocketAddrs for &[SocketAddr] {}

impl sealed::Sealed for &[SocketAddr] {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_ok(ResolvedAddrs::from_slice(self))
    }
}

impl ToSocketAddrs for str {}

impl sealed::Sealed for str {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::resolve_str(self)
    }
}

impl ToSocketAddrs for String {}

impl sealed::Sealed for String {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::resolve_str(self.as_str())
    }
}

impl ToSocketAddrs for (&str, u16) {}

impl sealed::Sealed for (&str, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::resolve_host_port(self.0, self.1)
    }
}

impl ToSocketAddrs for (String, u16) {}

impl sealed::Sealed for (String, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::resolve_host_port(self.0.as_str(), self.1)
    }
}

impl ToSocketAddrs for (&String, u16) {}

impl sealed::Sealed for (&String, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::resolve_host_port(self.0.as_str(), self.1)
    }
}

/// Resolves `addr` asynchronously into an iterator of [`SocketAddr`] values.
///
/// IP literals and typed socket addresses resolve immediately without
/// allocating or touching the DNS worker pool. Hostname lookups run off-core
/// on a lazily spawned, bounded DNS worker pool so the calling executor
/// remains responsive to other tasks and I/O.
///
/// # Examples
///
/// ```
/// use glommio::{net::lookup_host, LocalExecutor};
/// use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
///
/// let ex = LocalExecutor::default();
/// ex.run(async {
///     let addrs: Vec<SocketAddr> = lookup_host("127.0.0.1:8080").await.unwrap().collect();
///     assert_eq!(addrs, vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080))]);
/// });
/// ```
pub async fn lookup_host<A: ToSocketAddrs>(addr: A) -> Result<impl Iterator<Item = SocketAddr>> {
    Ok(addr.resolve().await?)
}

pub(crate) fn resolve_addrs<A: ToSocketAddrs>(addr: &A) -> ResolveFuture {
    addr.resolve()
}

#[cfg(test)]
mod tests {
    use super::{sealed::Sealed, *};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// IP literals and typed addresses resolve synchronously without invoking
    /// the DNS resolver or touching any worker thread.
    #[test]
    fn ip_literals_and_typed_addrs_bypass_dns_pool() {
        let called = Arc::new(AtomicUsize::new(0));
        let _guard = set_test_resolver({
            let called = Arc::clone(&called);
            move |_, _| {
                called.fetch_add(1, Ordering::SeqCst);
                Err(io::Error::other("DNS pool must not be called"))
            }
        });

        let v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));
        let v6 = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 8080, 0, 0));

        let check = |fut: ResolveFuture, expected: &[SocketAddr]| {
            let mut fut = fut;
            let got: Vec<_> = futures_lite::future::block_on(&mut fut).unwrap().collect();
            assert_eq!(got, expected);
        };

        check(v4.resolve(), &[v4]);
        check(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080).resolve(),
            &[v4],
        );
        check(
            SocketAddrV6::new(Ipv6Addr::LOCALHOST, 8080, 0, 0).resolve(),
            &[v6],
        );
        check((IpAddr::V4(Ipv4Addr::LOCALHOST), 8080).resolve(), &[v4]);
        check((Ipv4Addr::LOCALHOST, 8080).resolve(), &[v4]);
        check((Ipv6Addr::LOCALHOST, 8080).resolve(), &[v6]);
        check("127.0.0.1:8080".resolve(), &[v4]);
        check(String::from("127.0.0.1:8080").resolve(), &[v4]);
        check("[::1]:8080".resolve(), &[v6]);
        check(("127.0.0.1", 8080).resolve(), &[v4]);
        check(("::1", 8080).resolve(), &[v6]);
        check((String::from("127.0.0.1"), 8080).resolve(), &[v4]);
        let owned_host = String::from("::1");
        check((&owned_host, 8080).resolve(), &[v6]);
        let slice: &[SocketAddr] = &[v6, v4];
        check(slice.resolve(), &[v6, v4]);
        let empty: &[SocketAddr] = &[];
        check(empty.resolve(), &[]);

        let bad_no_port = futures_lite::future::block_on("no port here".resolve()).unwrap_err();
        assert_eq!(bad_no_port.kind(), io::ErrorKind::InvalidInput);
        let bad_port = futures_lite::future::block_on("example.com:abc".resolve()).unwrap_err();
        assert_eq!(bad_port.kind(), io::ErrorKind::InvalidInput);
        let bad_nul = futures_lite::future::block_on(("bad\0host", 80).resolve()).unwrap_err();
        assert_eq!(bad_nul.kind(), io::ErrorKind::InvalidInput);

        for invalid in [
            "2001:db8::1:80",
            "::1",
            "fe80::1",
            ":80",
            "[localhost]:80",
            "[127.0.0.1]:80",
            "[fe80::1%]:8080",
            "[fe80::1%lo%extra]:8080",
            "[[::1]]:8080",
            "[::1:8080",
            "::1]:8080",
        ] {
            let err = futures_lite::future::block_on(invalid.resolve()).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for {invalid:?}, got {err:?}"
            );
        }

        assert_eq!(called.load(Ordering::SeqCst), 0);
    }

    /// Bracketed scoped IPv6 strings (such as `"[fe80::1%lo]:8080"`) are
    /// validated and forwarded unbracketed (`"fe80::1%lo"`, `8080`) to the
    /// off-core resolver.
    #[test]
    fn bracketed_scoped_ipv6_unbrackets_before_lookup() {
        let pool = DnsPool::with_config(2, 4, Duration::from_millis(30));
        let seen = Arc::new(Mutex::new(None::<(String, u16)>));
        let expected = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 8080, 0, 1));
        let fut = {
            let _guard = set_test_resolver({
                let seen = Arc::clone(&seen);
                move |host, port| {
                    *seen.lock().unwrap() = Some((host.to_owned(), port));
                    Ok(vec![expected])
                }
            });
            ResolveFuture::resolve_str_on(&pool, "[fe80::1%lo]:8080")
        };

        let got: Vec<_> = futures_lite::future::block_on(fut).unwrap().collect();
        assert_eq!(got, vec![expected]);
        assert_eq!(
            *seen.lock().unwrap(),
            Some((String::from("fe80::1%lo"), 8080))
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while pool.total_threads() > 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Back-to-back concurrent submissions on an already-warm 1-thread pool
    /// immediately spawn a second worker via `in_flight` accounting, so a fast
    /// lookup is never head-of-line blocked behind a slow lookup.
    #[test]
    fn warm_pool_spawns_extra_worker_on_concurrent_burst() {
        let pool = DnsPool::with_config(4, 16, Duration::from_millis(200));

        let warm_fut = {
            let _guard =
                set_test_resolver(|_, port| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]));
            pool.resolve("warm.test".into(), 8000)
        };
        let _ = futures_lite::future::block_on(warm_fut).unwrap();
        assert_eq!(pool.total_threads(), 1);
        assert_eq!(pool.in_flight(), 0);

        let release_slow = Arc::new(AtomicBool::new(false));
        let slow_fut = {
            let _guard = set_test_resolver({
                let release_slow = Arc::clone(&release_slow);
                move |_, port| {
                    while !release_slow.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
                }
            });
            pool.resolve("slow-burst.test".into(), 8001)
        };
        let fast_fut = {
            let _guard =
                set_test_resolver(|_, port| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]));
            pool.resolve("fast-burst.test".into(), 8002)
        };

        assert_eq!(pool.total_threads(), 2);

        let got_fast: Vec<_> = futures_lite::future::block_on(fast_fut).unwrap().collect();
        assert_eq!(got_fast, vec![SocketAddr::from(([127, 0, 0, 1], 8002))]);

        release_slow.store(true, Ordering::SeqCst);
        let got_slow: Vec<_> = futures_lite::future::block_on(slow_fut).unwrap().collect();
        assert_eq!(got_slow, vec![SocketAddr::from(([127, 0, 0, 1], 8001))]);
        assert_eq!(pool.in_flight(), 0);

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while pool.total_threads() > 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A cancelled queued DNS lookup skips calling the resolver, and a
    /// panicking resolver is caught cleanly without poisoning the pool.
    #[test]
    fn custom_dns_pool_cancel_before_start_panic_isolation_and_idle_exit() {
        let pool = DnsPool::with_config(1, 8, Duration::from_millis(30));
        assert_eq!(pool.total_threads(), 0);

        let gate_entered = Arc::new(AtomicBool::new(false));
        let release_gate = Arc::new(AtomicBool::new(false));
        let skipped_ran = Arc::new(AtomicBool::new(false));

        let blocking_fut = {
            let _guard = set_test_resolver({
                let gate_entered = Arc::clone(&gate_entered);
                let release_gate = Arc::clone(&release_gate);
                move |_, port| {
                    gate_entered.store(true, Ordering::SeqCst);
                    while !release_gate.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
                }
            });
            pool.resolve("slow.test".into(), 1001)
        };

        while !gate_entered.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(pool.total_threads(), 1);

        let cancelled_fut = {
            let _guard = set_test_resolver({
                let skipped_ran = Arc::clone(&skipped_ran);
                move |_, _| {
                    skipped_ran.store(true, Ordering::SeqCst);
                    Ok(vec![])
                }
            });
            pool.resolve("cancelled.test".into(), 1002)
        };
        drop(cancelled_fut);

        let panic_fut = {
            let _guard = set_test_resolver(|_, _| -> io::Result<Vec<SocketAddr>> {
                panic!("simulated resolver panic");
            });
            pool.resolve("panic.test".into(), 1003)
        };

        let follow_up_fut = {
            let _guard =
                set_test_resolver(|_, port| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]));
            pool.resolve("ok.test".into(), 1004)
        };

        release_gate.store(true, Ordering::SeqCst);

        let got_slow: Vec<_> = futures_lite::future::block_on(blocking_fut)
            .unwrap()
            .collect();
        assert_eq!(got_slow, vec![SocketAddr::from(([127, 0, 0, 1], 1001))]);

        let err = futures_lite::future::block_on(panic_fut).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);

        let got_ok: Vec<_> = futures_lite::future::block_on(follow_up_fut)
            .unwrap()
            .collect();
        assert_eq!(got_ok, vec![SocketAddr::from(([127, 0, 0, 1], 1004))]);
        assert!(!skipped_ran.load(Ordering::SeqCst));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while pool.total_threads() > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "idle DNS worker did not exit"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let after_idle_fut = {
            let _guard =
                set_test_resolver(|_, port| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]));
            pool.resolve("respawn.test".into(), 1005)
        };
        let got_respawn: Vec<_> = futures_lite::future::block_on(after_idle_fut)
            .unwrap()
            .collect();
        assert_eq!(got_respawn, vec![SocketAddr::from(([127, 0, 0, 1], 1005))]);
    }

    /// A blackholed DNS lookup neither blocks sibling tasks on the executor
    /// nor starves the executor's 1-thread `BlockingThreadPool`, and dropping
    /// the executor while DNS is still stuck does not hang.
    #[cfg(not(miri))]
    #[test]
    fn slow_dns_does_not_block_executor_or_blocking_pool_or_shutdown() {
        let release = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicBool::new(false));

        let drop_elapsed = {
            let release = Arc::clone(&release);
            let started = Arc::clone(&started);
            let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .make()
                .unwrap();
            ex.run(async move {
                let _guard = set_test_resolver({
                    let release = Arc::clone(&release);
                    let started = Arc::clone(&started);
                    move |_, port| {
                        started.store(true, Ordering::SeqCst);
                        while !release.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
                    }
                });

                let _stuck_dns = crate::spawn_local(async move {
                    let _ = lookup_host("blackholed.test:80").await;
                })
                .detach();

                while !started.load(Ordering::SeqCst) {
                    crate::timer::Timer::new(Duration::from_millis(1)).await;
                }

                let blocking_res = crate::executor().spawn_blocking(|| 42usize).await;
                assert_eq!(blocking_res, 42);
            });
            let drop_start = std::time::Instant::now();
            drop(ex);
            drop_start.elapsed()
        };

        release.store(true, Ordering::SeqCst);
        assert!(
            drop_elapsed < Duration::from_secs(1),
            "executor drop hung for {drop_elapsed:?} while DNS lookup was in flight"
        );
    }

    /// A DNS worker lazily spawned from a CPU-pinned executor resets its
    /// affinity back to the process's initial CPU set when more than one CPU
    /// is available.
    #[cfg(not(miri))]
    #[test]
    fn dns_worker_resets_affinity_off_pinned_executor() {
        record_initial_affinity();
        let pid = nix::unistd::Pid::from_raw(0);
        let initial = nix::sched::sched_getaffinity(pid).unwrap();
        let initial_cpus: usize = (0..nix::sched::CpuSet::count())
            .filter(|&cpu| initial.is_set(cpu).unwrap())
            .count();
        if initial_cpus < 2 {
            return;
        }
        let first_cpu = (0..nix::sched::CpuSet::count())
            .find(|&cpu| initial.is_set(cpu).unwrap())
            .unwrap();

        let worker_cpus = crate::LocalExecutorBuilder::new(crate::Placement::Fixed(first_cpu))
            .spawn(move || async move {
                let pool = DnsPool::with_config(1, 4, Duration::from_millis(20));
                let seen = Arc::new(AtomicUsize::new(0));
                let fut = {
                    let _guard = set_test_resolver({
                        let seen = Arc::clone(&seen);
                        move |_, port| {
                            let aff = nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(0))
                                .unwrap();
                            let count = (0..nix::sched::CpuSet::count())
                                .filter(|&cpu| aff.is_set(cpu).unwrap())
                                .count();
                            seen.store(count, Ordering::SeqCst);
                            Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
                        }
                    });
                    pool.resolve("affinity.test".into(), 80)
                };
                let _ = fut.await.unwrap();
                seen.load(Ordering::SeqCst)
            })
            .unwrap()
            .join()
            .unwrap();

        assert_eq!(worker_cpus, initial_cpus);
    }

    /// A slow DNS lookup gated inside the resolver neither blocks the pinned
    /// executor core nor stalls sibling `Timer` tasks, and completes both
    /// `lookup_host` and `TcpStream::connect` cleanly once unblocked.
    #[cfg(not(miri))]
    #[test]
    fn slow_dns_allows_sibling_timers_to_tick_on_pinned_core() {
        use futures_lite::{
            future::zip,
            io::{AsyncReadExt, AsyncWriteExt},
        };

        record_initial_affinity();
        let placement = nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(0))
            .ok()
            .and_then(|mask| {
                (0..nix::sched::CpuSet::count()).find(|&cpu| mask.is_set(cpu).unwrap_or(false))
            })
            .map_or(crate::Placement::Unbound, crate::Placement::Fixed);

        crate::LocalExecutorBuilder::new(placement)
            .spawn(move || async move {
                let listener = crate::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let live_addr = listener.local_addr().unwrap();
                let port = live_addr.port();

                let lookup_entered = Arc::new(AtomicBool::new(false));
                let lookup_done = Arc::new(AtomicBool::new(false));
                let (lookup_tx, lookup_rx) = flume::bounded::<()>(1);
                let lookup_task = {
                    let _guard = set_test_resolver({
                        let lookup_entered = Arc::clone(&lookup_entered);
                        move |_, _| {
                            lookup_entered.store(true, Ordering::SeqCst);
                            let _ = lookup_rx.recv();
                            Ok(vec![live_addr])
                        }
                    });
                    let lookup_done = Arc::clone(&lookup_done);
                    let task = crate::spawn_local(async move {
                        let addrs: Vec<SocketAddr> = lookup_host(("gated-lookup.test", port))
                            .await
                            .unwrap()
                            .collect();
                        lookup_done.store(true, Ordering::SeqCst);
                        addrs
                    });
                    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
                    while !lookup_entered.load(Ordering::SeqCst) {
                        assert!(
                            std::time::Instant::now() < wait_deadline,
                            "gated lookup_host resolver never started"
                        );
                        crate::timer::Timer::new(Duration::from_millis(1)).await;
                    }
                    task
                };

                let mut lookup_ticks = 0usize;
                for _ in 0..5 {
                    assert!(
                        !lookup_done.load(Ordering::SeqCst),
                        "lookup_host finished before gate was released"
                    );
                    crate::timer::Timer::new(Duration::from_millis(2)).await;
                    lookup_ticks += 1;
                }
                assert_eq!(lookup_ticks, 5);

                lookup_tx.send(()).unwrap();
                let resolved = lookup_task.await;
                assert_eq!(resolved, vec![live_addr]);
                assert!(lookup_done.load(Ordering::SeqCst));

                let connect_entered = Arc::new(AtomicBool::new(false));
                let connect_done = Arc::new(AtomicBool::new(false));
                let (connect_tx, connect_rx) = flume::bounded::<()>(1);
                let connect_task = {
                    let _guard = set_test_resolver({
                        let connect_entered = Arc::clone(&connect_entered);
                        move |_, _| {
                            connect_entered.store(true, Ordering::SeqCst);
                            let _ = connect_rx.recv();
                            Ok(vec![live_addr])
                        }
                    });
                    let connect_done = Arc::clone(&connect_done);
                    let task = crate::spawn_local(async move {
                        let stream = crate::net::TcpStream::connect(("gated-connect.test", port))
                            .await
                            .unwrap();
                        connect_done.store(true, Ordering::SeqCst);
                        stream
                    });
                    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
                    while !connect_entered.load(Ordering::SeqCst) {
                        assert!(
                            std::time::Instant::now() < wait_deadline,
                            "gated TcpStream::connect resolver never started"
                        );
                        crate::timer::Timer::new(Duration::from_millis(1)).await;
                    }
                    task
                };

                let sibling_ticks = std::rc::Rc::new(std::cell::Cell::new(0usize));
                let sibling = crate::spawn_local({
                    let sibling_ticks = std::rc::Rc::clone(&sibling_ticks);
                    let connect_done = Arc::clone(&connect_done);
                    async move {
                        for _ in 0..5 {
                            assert!(
                                !connect_done.load(Ordering::SeqCst),
                                "TcpStream::connect finished before DNS gate was released"
                            );
                            crate::timer::Timer::new(Duration::from_millis(2)).await;
                            sibling_ticks.set(sibling_ticks.get() + 1);
                        }
                    }
                });
                sibling.await;
                assert_eq!(sibling_ticks.get(), 5);

                connect_tx.send(()).unwrap();
                let (server_res, mut client) = zip(listener.accept(), connect_task).await;
                let mut server = server_res.unwrap();
                assert!(connect_done.load(Ordering::SeqCst));
                assert_eq!(client.peer_addr().unwrap(), live_addr);

                client.write_all(b"ok").await.unwrap();
                let mut buf = [0u8; 2];
                server.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"ok");
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
