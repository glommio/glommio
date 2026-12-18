//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//!

use std::{
    cell::{Cell, RefCell},
    collections::{btree_map::Entry, BTreeMap},
    fmt,
    future::Future,
    io, mem,
    ops::Deref,
    os::unix::io::{AsRawFd, OwnedFd, RawFd},
    rc::Rc,
    sync::Arc,
    task::Waker,
    time::{Duration, Instant},
};

use glommio_core::{
    reactor::{AsCoreReactor, CoreReactor, ReactorDriver},
    time::StdClock,
};
use io_uring::CompletionStatus;
use nix::sys::socket::{MsgFlags, SockaddrLike, SockaddrStorage};
use smallvec::SmallVec;

use crate::sys::source::{ConnectAddr, NativePath, RecvMsgStorage, SendMsgStorage, StatxStorage};
use crate::{
    io::{FileScheduler, IoScheduler, ScheduledSource},
    sys::{
        self, blocking::BlockingThreadPool, common_flags, read_flags, DirectIo, DmaBuffer,
        DmaSource, IoBuffer, PollableStatus, SleepNotifier, Source, SourceType, StatsCollection,
        MAX_RW_COUNT,
    },
    IoRequirements, IoStats, Latency, TaskQueueHandle,
};
use nix::poll::PollFlags;

use crate::timer::TimerId;

struct SharedChannels {
    id: u64,
    /// How much room each connected channel has, for as long as it is connected.
    checkers: BTreeMap<u64, Box<dyn Fn() -> usize>>,
    /// Wakers waiting on a channel. A channel has an entry only while some do.
    pending: BTreeMap<u64, SmallVec<[Waker; 1]>>,
    /// Halves waiting in `connect()` for their peer.
    connecting: BTreeMap<u64, Connecting>,
}

/// A shared channel half waiting in `connect()`.
struct Connecting {
    /// Whether the peer has connected yet.
    peer_connected: Rc<dyn Fn() -> bool>,
    /// What to wake once it has.
    waker: Waker,
}

impl SharedChannels {
    fn new() -> SharedChannels {
        SharedChannels {
            id: 0,
            checkers: BTreeMap::new(),
            pending: BTreeMap::new(),
            connecting: BTreeMap::new(),
        }
    }

    /// Detaches ready wakers so their callbacks can reenter the registry.
    fn take_ready_wakers(&mut self) -> SmallVec<[Waker; 8]> {
        let mut ready = SmallVec::new();
        ready.extend(
            self.connecting
                .extract_if(.., |_, connecting| (connecting.peer_connected)())
                .map(|(_, connecting)| connecting.waker),
        );

        let Self {
            checkers, pending, ..
        } = self;
        pending.retain(|id, wakers| {
            let room = std::cmp::min(checkers[id](), wakers.len());
            ready.extend(wakers.drain(0..room).rev());
            !wakers.is_empty()
        });
        ready
    }
}

/// Linux `io_uring` platform driver backing [`CoreReactor`] inside [`Reactor`].
///
/// Field declaration order drops `preempt_status` and `shared_channels` before
/// `sys` so raw completion-queue pointers in `preempt_status` and pending
/// channel wakers never outlive the underlying `io_uring` rings.
pub(crate) struct LinuxUringDriver {
    /// Whether the latency ring has events waiting. Taken once at startup:
    /// `need_preempt` runs constantly and must not borrow the ring to ask.
    preempt_status: CompletionStatus,

    /// Cached owning executor ID so hot timer registration avoids chasing
    /// `sys.notifier`'s `Arc`.
    executor_id: usize,

    /// Fast-path guard avoiding `shared_channels` borrows and map scans on
    /// passes where no shared channel has connecting or pending wakers.
    has_shared_channel_waiters: Cell<bool>,

    shared_channels: RefCell<SharedChannels>,

    io_scheduler: Rc<IoScheduler>,

    /// Raw `io_uring` reactor bindings.
    pub(crate) sys: sys::Reactor,

    /// Counts how many times `wait_with_recheck` parked in the kernel, so tests
    /// can assert exact park counts without wall-clock timeouts.
    #[cfg(test)]
    park_count: Cell<usize>,
}

impl LinuxUringDriver {
    #[inline]
    fn refresh_shared_channel_waiters(&self, channels: &SharedChannels) {
        self.has_shared_channel_waiters
            .set(!channels.connecting.is_empty() || !channels.pending.is_empty());
    }

    /// Releases the channel registry before local or foreign wake callbacks.
    #[inline]
    fn process_shared_channels(&self) -> usize {
        let processed = if self.has_shared_channel_waiters.get() {
            self.process_shared_channels_slow()
        } else {
            0
        };
        processed + self.sys.process_foreign_wakes()
    }

    #[inline(never)]
    fn process_shared_channels_slow(&self) -> usize {
        let ready = {
            let mut channels = self.shared_channels.borrow_mut();
            let ready = channels.take_ready_wakers();
            self.refresh_shared_channel_waiters(&channels);
            ready
        };
        let processed = ready.len();
        for waker in ready {
            wake!(waker);
        }
        processed
    }
}

impl fmt::Debug for LinuxUringDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad("LinuxUringDriver { .. }")
    }
}

impl ReactorDriver for LinuxUringDriver {
    type Clock = StdClock;
    type Error = io::Error;

    #[inline(always)]
    fn clock(&self) -> &Self::Clock {
        &StdClock
    }

    #[inline(always)]
    fn need_preempt(&self) -> bool {
        !self.preempt_status.is_empty()
    }

    #[inline]
    fn current_slice_is_latency_sensitive(&self) -> Option<bool> {
        crate::executor::slice_is_running_on_id(self.executor_id).then(|| {
            matches!(
                self.io_scheduler.requirements().latency_req,
                Latency::Matters(_)
            )
        })
    }

    #[inline]
    fn begin_pass(&self) {
        self.sys.begin_pass();
    }

    #[inline]
    fn poll_io(&self, woke: &mut usize) -> io::Result<()> {
        self.sys.poll_io(woke)
    }

    #[inline]
    fn process_remote_events(&self) -> usize {
        self.process_shared_channels()
    }

    #[inline]
    fn wake_timer(&self, waker: Waker) {
        wake!(waker);
    }

    fn wait(
        &self,
        preempt_timer: impl Fn() -> Option<Duration>,
        next_user_timer: impl FnOnce() -> Option<Duration>,
        latency_timer: Option<(Instant, Duration)>,
        may_sleep: bool,
        recheck_throttles: bool,
        woke: usize,
    ) -> io::Result<bool> {
        let parked = self.sys.wait_with_recheck(
            preempt_timer,
            next_user_timer,
            latency_timer,
            may_sleep,
            recheck_throttles,
            woke,
            || self.process_shared_channels(),
        )?;
        #[cfg(test)]
        if parked {
            self.park_count.set(self.park_count.get() + 1);
        }
        Ok(parked)
    }

    #[inline]
    fn tighten_preempt_timer(&self, latency: Duration) {
        let _ = self.sys.tighten_preempt_timer(latency);
    }

    #[inline]
    fn hasten_latency_timer(&self, deadline: Instant) {
        let _ = self.sys.hasten_latency_timer(deadline);
    }

    #[inline]
    fn latency_timer_fired(&self) -> bool {
        self.sys.latency_timer_fired()
    }

    #[inline]
    fn take_deferred_latency_timer(&self) -> bool {
        self.sys.take_deferred_latency_timer()
    }
}

/// The reactor.
///
/// Every async I/O handle and every timer is registered here. Invocations of
/// [`run()`][`crate::run()`] poll the reactor to periodically check for new
/// events.
///
/// Embeds [`CoreReactor<LinuxUringDriver>`] inline so timers hold a single
/// `Weak<Reactor>` and [`Self::need_preempt`] stays a single atomic load
/// without extra indirection.
pub(crate) struct Reactor {
    core: CoreReactor<LinuxUringDriver>,
    record_io_latencies: bool,
}

impl Deref for Reactor {
    type Target = LinuxUringDriver;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        self.core.driver()
    }
}

impl AsCoreReactor for Reactor {
    type Driver = LinuxUringDriver;

    #[inline(always)]
    fn core_reactor(&self) -> &CoreReactor<LinuxUringDriver> {
        &self.core
    }
}

impl Reactor {
    pub(crate) fn new(
        notifier: Arc<SleepNotifier>,
        io_memory: usize,
        ring_depth: usize,
        record_io_latencies: bool,
        blocking_thread: BlockingThreadPool,
        recv_buffers: crate::executor::RecvBuffers,
    ) -> crate::Result<Reactor, ()> {
        let sys = sys::Reactor::new(
            notifier,
            io_memory,
            ring_depth,
            blocking_thread,
            recv_buffers,
        )?;
        let preempt_status = sys.preempt_status();
        let executor_id = sys.id();
        let driver = LinuxUringDriver {
            preempt_status,
            executor_id,
            has_shared_channel_waiters: Cell::new(false),
            shared_channels: RefCell::new(SharedChannels::new()),
            io_scheduler: Rc::new(IoScheduler::new()),
            sys,
            #[cfg(test)]
            park_count: Cell::new(0),
        };
        Ok(Reactor {
            core: CoreReactor::new(driver),
            record_io_latencies,
        })
    }

    /// Says whether any `Latency::Matters` queue exists.
    pub(crate) fn inform_latency_queues(&self, exist: bool) {
        self.core.inform_latency_queues(exist);
    }

    /// Ends the running slice within `latency` of now, that of a queue just
    /// created, if the preempt timer armed would end it later. The next pass
    /// arms the preempt timer for the new queue; until then the slice runs
    /// under the one armed before the queue existed. A submission the kernel
    /// refuses is left for the next pass to report.
    pub(crate) fn tighten_preempt_timer(&self, latency: Duration) {
        self.core.tighten_preempt_timer(latency);
    }

    pub(crate) fn io_stats(&self) -> IoStats {
        self.sys.io_stats()
    }

    pub(crate) fn task_queue_io_stats(&self, handle: &TaskQueueHandle) -> Option<IoStats> {
        self.sys.task_queue_io_stats(handle)
    }

    #[inline(always)]
    pub(crate) fn need_preempt(&self) -> bool {
        self.core.need_preempt()
    }

    pub(crate) fn install_eventfd(&self) {
        self.sys.install_eventfd();
    }

    pub(crate) fn id(&self) -> usize {
        self.sys.id()
    }

    pub(crate) fn ring_depth(&self) -> usize {
        self.sys.ring_depth()
    }

    fn new_source(
        &self,
        raw: RawFd,
        stype: SourceType,
        stats_collection: Option<&'static StatsCollection>,
    ) -> Source {
        sys::Source::new(
            self.io_scheduler.requirements(),
            raw,
            stype,
            stats_collection,
            Some(crate::executor().current_task_queue()),
        )
    }

    pub(crate) fn inform_io_requirements(&self, req: IoRequirements) {
        self.io_scheduler.inform_requirements(req);
    }

    /// Returns the I/O requirements to restore after a temporary cleanup context.
    pub(crate) fn io_requirements(&self) -> IoRequirements {
        self.io_scheduler.requirements()
    }

    pub(crate) fn register_shared_channel<F>(&self, test_function: Box<F>) -> u64
    where
        F: Fn() -> usize + 'static,
    {
        let mut channels = self.shared_channels.borrow_mut();
        let id = channels.id;
        channels.id += 1;
        let ret = channels.checkers.insert(id, test_function);
        assert!(ret.is_none());
        id
    }

    /// How many shared channel halves the reactor still holds anything for,
    /// a room check or a waiting waker.
    #[cfg(test)]
    pub(crate) fn registered_shared_channels(&self) -> usize {
        let channels = self.shared_channels.borrow();
        let mut ids: Vec<u64> = channels
            .checkers
            .keys()
            .chain(channels.pending.keys())
            .chain(channels.connecting.keys())
            .copied()
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids.len()
    }

    /// How many wakers wait on the shared channel half `id`.
    #[cfg(test)]
    pub(crate) fn shared_channel_wakers(&self, id: u64) -> usize {
        self.shared_channels
            .borrow()
            .pending
            .get(&id)
            .map_or(0, |wakers| wakers.len())
    }

    pub(crate) fn unregister_shared_channel(&self, id: u64) {
        let mut channels = self.shared_channels.borrow_mut();
        let removed = (
            channels.checkers.remove(&id),
            channels.pending.remove(&id),
            channels.connecting.remove(&id),
        );
        self.refresh_shared_channel_waiters(&channels);
        drop(channels);
        drop(removed);
    }

    /// Wakes `waker` once `peer_connected` holds for the half `id`, in place
    /// of whatever waker `id` waited with before.
    ///
    /// Only the peer's `notify`, sent once it has connected or been dropped,
    /// wakes this executor for it, so `peer_connected` is checked on every
    /// reactor pass, including the drain before a park.
    pub(crate) fn wait_for_shared_channel_peer(
        &self,
        id: u64,
        peer_connected: &Rc<dyn Fn() -> bool>,
        waker: &Waker,
    ) {
        let mut channels = self.shared_channels.borrow_mut();
        let replaced = match channels.connecting.entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(Connecting {
                    peer_connected: peer_connected.clone(),
                    waker: waker.clone(),
                });
                None
            }
            Entry::Occupied(entry) => {
                let current = &mut entry.into_mut().waker;
                (!current.will_wake(waker)).then(|| mem::replace(current, waker.clone()))
            }
        };
        self.has_shared_channel_waiters.set(true);
        drop(channels);
        drop(replaced);
    }

    /// Withdraws what [`wait_for_shared_channel_peer`] registered for `id`.
    ///
    /// [`wait_for_shared_channel_peer`]: Self::wait_for_shared_channel_peer
    pub(crate) fn stop_waiting_for_shared_channel_peer(&self, id: u64) {
        let removed = {
            let mut channels = self.shared_channels.borrow_mut();
            let removed = channels.connecting.remove(&id);
            self.refresh_shared_channel_waiters(&channels);
            removed
        };
        drop(removed);
    }

    /// Queues `waker` for the half `id`, unless it is queued there already.
    pub(crate) fn add_shared_channel_waker(&self, id: u64, waker: &Waker) {
        let mut channels = self.shared_channels.borrow_mut();
        match channels.pending.entry(id) {
            Entry::Occupied(mut slot) => {
                let wakers = slot.get_mut();
                if !wakers.iter().any(|queued| queued.will_wake(waker)) {
                    wakers.push(waker.clone());
                }
            }
            Entry::Vacant(slot) => {
                let mut wakers = SmallVec::new();
                wakers.push(waker.clone());
                slot.insert(wakers);
            }
        }
        self.has_shared_channel_waiters.set(true);
    }

    pub(crate) fn alloc_dma_buffer(&self, size: usize) -> DmaBuffer {
        self.sys.alloc_dma_buffer(size)
    }

    pub(crate) fn write_dma(
        &self,
        raw: RawFd,
        buf: DmaSource,
        pos: u64,
        pollable: PollableStatus,
    ) -> Source {
        const STATS: StatsCollection = StatsCollection {
            fulfilled: Some(|result, stats, op_count| {
                if let Ok(result) = result {
                    stats.file_writes += op_count;
                    stats.file_bytes_written += *result as u64 * op_count;
                }
            }),
            reused: None,
            latency: None,
        };

        let source = self.new_source(
            raw,
            SourceType::Write(pollable, IoBuffer::DmaSource(buf)),
            Some(&STATS),
        );
        self.sys.write_dma(&source, pos);
        source
    }

    pub(crate) fn copy_file_range(
        &self,
        fd_in: RawFd,
        off_in: u64,
        fd_out: RawFd,
        off_out: u64,
        len: usize,
    ) -> impl Future<Output = Source> {
        const STATS: StatsCollection = StatsCollection {
            fulfilled: Some(|result, stats, op_count| {
                if let Ok(result) = result {
                    let len = *result as u64 * op_count;

                    stats.file_reads += op_count;
                    stats.file_bytes_read += len;
                    stats.file_writes += op_count;
                    stats.file_bytes_written += len;
                }
            }),
            reused: None,
            latency: None,
        };

        let source = self.new_source(
            fd_out,
            SourceType::CopyFileRange(fd_in, off_in, len),
            Some(&STATS),
        );
        let waiter = self.sys.copy_file_range(&source, off_out);
        async move {
            waiter.await;
            source
        }
    }

    pub(crate) fn write_buffered(&self, raw: RawFd, buf: Vec<u8>, pos: u64) -> Source {
        const STATS: StatsCollection = StatsCollection {
            fulfilled: Some(|result, stats, op_count| {
                if let Ok(result) = result {
                    stats.file_buffered_writes += op_count;
                    stats.file_buffered_bytes_written += *result as u64 * op_count;
                }
            }),
            reused: None,
            latency: None,
        };

        let source = self.new_source(
            raw,
            SourceType::Write(
                PollableStatus::NonPollable(DirectIo::Disabled),
                IoBuffer::Buffered(buf),
            ),
            Some(&STATS),
        );
        self.sys.write_buffered(&source, pos);
        source
    }

    pub(crate) fn connect(&self, raw: RawFd, addr: impl SockaddrLike) -> Source {
        let source = self.new_source(raw, SourceType::Connect(None, ConnectAddr::new(addr)), None);
        self.sys.connect(&source);
        source
    }

    pub(crate) fn connect_owned(&self, fd: OwnedFd, addr: impl SockaddrLike) -> Source {
        let raw = fd.as_raw_fd();
        let source = self.new_source(
            raw,
            SourceType::Connect(Some(fd), ConnectAddr::new(addr)),
            None,
        );
        self.sys.connect(&source);
        source
    }

    pub(crate) fn connect_owned_timeout(
        &self,
        fd: OwnedFd,
        addr: SockaddrStorage,
        d: Duration,
    ) -> Source {
        let raw = fd.as_raw_fd();
        let source = self.new_source(
            raw,
            SourceType::Connect(Some(fd), ConnectAddr::new(addr)),
            None,
        );
        source.set_timeout(d);
        self.sys.connect(&source);
        source
    }

    pub(crate) fn accept(&self, raw: RawFd) -> Source {
        let source = self.new_source(raw, SourceType::Accept, None);
        self.sys.accept(&source);
        source
    }

    pub(crate) fn poll_read_ready(&self, fd: RawFd) -> Source {
        let source = self.new_source(fd, SourceType::PollAdd, None);
        self.sys.poll_ready(&source, common_flags() | read_flags());
        source
    }

    pub(crate) fn poll_write_ready(&self, fd: RawFd) -> Source {
        let source = self.new_source(fd, SourceType::PollAdd, None);
        self.sys
            .poll_ready(&source, common_flags() | PollFlags::POLLOUT);
        source
    }

    pub(crate) fn rushed_send(
        &self,
        fd: RawFd,
        buf: DmaBuffer,
        timeout: Option<Duration>,
    ) -> io::Result<Source> {
        let source = self.new_source(fd, SourceType::SockSend(buf), None);
        if let Some(timeout) = timeout {
            source.set_timeout(timeout);
        }
        self.sys.send(&source, crate::net::SEND_FLAGS);
        self.rush_dispatch(&source)?;
        Ok(source)
    }

    pub(crate) fn rushed_sendmsg(
        &self,
        fd: RawFd,
        buf: DmaBuffer,
        addr: impl nix::sys::socket::SockaddrLike,
        timeout: Option<Duration>,
    ) -> io::Result<Source> {
        let source = self.new_source(
            fd,
            SourceType::SockSendMsg(SendMsgStorage::new(buf, addr)),
            None,
        );
        if let Some(timeout) = timeout {
            source.set_timeout(timeout);
        }

        self.sys.sendmsg(&source, crate::net::SEND_FLAGS);
        self.rush_dispatch(&source)?;
        Ok(source)
    }

    pub(crate) fn rushed_recvmsg(
        &self,
        fd: RawFd,
        size: usize,
        flags: MsgFlags,
        timeout: Option<Duration>,
    ) -> io::Result<Source> {
        let source = self.new_source(
            fd,
            SourceType::SockRecvMsg(None, RecvMsgStorage::new()),
            None,
        );
        if let Some(timeout) = timeout {
            source.set_timeout(timeout);
        }
        self.sys.recvmsg(&source, size, flags);
        self.rush_dispatch(&source)?;
        Ok(source)
    }

    pub(crate) fn rushed_recv(
        &self,
        fd: RawFd,
        size: usize,
        flags: MsgFlags,
        timeout: Option<Duration>,
    ) -> io::Result<Source> {
        let source = self.new_source(fd, SourceType::SockRecv(None), None);
        if let Some(timeout) = timeout {
            source.set_timeout(timeout);
        }
        self.sys.recv(&source, size, flags);
        self.rush_dispatch(&source)?;
        Ok(source)
    }

    /// Arms a multishot receive on `fd`, or returns `None` when this
    /// executor has no receive buffers or the kernel refused the flag.
    /// `wanted` is how many bytes the owner can take at once, its own
    /// buffer; the request is cancelled once it has queued more than that.
    /// At least two kernel buffers, so a bundle can always land. The
    /// ceiling is checked as completions are reaped, so one visit to the
    /// ring can still overshoot by whatever the socket held, up to every
    /// free buffer; see [`sys::RecvMultiState::ceiling`].
    pub(crate) fn recv_multi(&self, fd: RawFd, wanted: usize) -> Option<Source> {
        let buffers = self.sys.recv_buffers()?;
        let bundle = self.sys.recv_multi_bundles();
        let ceiling = wanted.max(2 * buffers.borrow().size());
        let source = self.new_source(
            fd,
            SourceType::RecvMulti(sys::RecvMultiState::new(buffers, bundle, ceiling)),
            None,
        );
        self.sys.recv_multi(&source, bundle);
        Some(source)
    }

    /// The kernel answered a multishot receive with EINVAL. If it was asking
    /// for bundles, those are given up and the plain form is tried; if not,
    /// multishot itself is given up on this executor.
    pub(crate) fn refuse_recv_multi(&self, was_bundled: bool) {
        if was_bundled {
            self.sys.refuse_bundle()
        } else {
            self.sys.refuse_recv_multi()
        }
    }

    /// See [`sys::Reactor::note_recv_buffers_exhausted`].
    pub(crate) fn note_recv_buffers_exhausted(&self) {
        self.sys.note_recv_buffers_exhausted()
    }

    /// See [`sys::Reactor::reap_socket_completions`].
    pub(crate) fn reap_socket_completions(&self) -> io::Result<usize> {
        self.sys.reap_socket_completions()
    }

    /// See [`sys::Reactor::socket_ring_busy`].
    pub(crate) fn socket_ring_busy(&self) -> bool {
        self.sys.socket_ring_busy()
    }

    /// A completion-based read into `buffer`, which stays in the `Source`
    /// until the read completes.
    pub(crate) fn recv_into(&self, fd: RawFd, buffer: crate::net::OwnedRxBuf) -> Source {
        let source = self.new_source(fd, SourceType::SockRecvInto(Some(buffer)), None);
        self.sys.recv_into(&source, MsgFlags::empty());
        source
    }

    pub(crate) fn recv(&self, fd: RawFd, size: usize, flags: MsgFlags) -> Source {
        let source = self.new_source(fd, SourceType::SockRecv(None), None);
        self.sys.recv(&source, size, flags);
        source
    }

    pub(crate) fn read_dma(
        &self,
        raw: RawFd,
        pos: u64,
        size: usize,
        pollable: PollableStatus,
        scheduler: Option<&FileScheduler>,
    ) -> ScheduledSource {
        const STATS: StatsCollection = StatsCollection {
            fulfilled: Some(|result, stats, op_count| {
                if let Ok(result) = result {
                    stats.file_reads += op_count;
                    stats.file_bytes_read += *result as u64 * op_count;
                }
            }),
            reused: Some(|result, stats, op_count| {
                if let Ok(result) = result {
                    stats.file_deduped_reads += op_count;
                    stats.file_deduped_bytes_read += *result as u64 * op_count;
                }
            }),
            latency: Some(|pre_lat, io_lat, post_lat, stats| {
                stats
                    .pre_reactor_io_scheduler_latency_us
                    .add(pre_lat.as_micros() as f64);
                stats.io_latency_us.add(io_lat.as_micros() as f64);
                stats
                    .post_reactor_io_scheduler_latency_us
                    .add(post_lat.as_micros() as f64)
            }),
        };
        const STATS_WITHOUT_LATENCY: StatsCollection = StatsCollection {
            latency: None,
            ..STATS
        };
        let stats = if self.record_io_latencies {
            &STATS
        } else {
            &STATS_WITHOUT_LATENCY
        };

        let size = size.min(MAX_RW_COUNT);
        let source = self.new_source(raw, SourceType::Read(pollable, None), Some(stats));

        if let Some(scheduler) = scheduler {
            if let Some(source) = scheduler
                .consume_scheduled(pos..pos.saturating_add(size as u64), source.task_queue())
            {
                source
            } else {
                self.sys.read_dma(&source, pos, size);
                scheduler.schedule(source, pos..pos.saturating_add(size as u64))
            }
        } else {
            self.sys.read_dma(&source, pos, size);
            ScheduledSource::new_raw(source, pos..pos.saturating_add(size as u64))
        }
    }

    pub(crate) fn read_buffered(
        &self,
        raw: RawFd,
        pos: u64,
        size: usize,
        scheduler: Option<&FileScheduler>,
    ) -> ScheduledSource {
        let size = size.min(MAX_RW_COUNT);
        let source = self.new_source(
            raw,
            SourceType::Read(PollableStatus::NonPollable(DirectIo::Disabled), None),
            Some(self.buffered_read_stats()),
        );

        if let Some(scheduler) = scheduler {
            if let Some(source) = scheduler
                .consume_scheduled(pos..pos.saturating_add(size as u64), source.task_queue())
            {
                source
            } else {
                self.sys.read_buffered(&source, pos, size);
                scheduler.schedule(source, pos..pos.saturating_add(size as u64))
            }
        } else {
            self.sys.read_buffered(&source, pos, size);
            ScheduledSource::new_raw(source, pos..pos.saturating_add(size as u64))
        }
    }

    /// Reads from wherever the descriptor's own offset is, and advances it, as
    /// `read(2)` does. For descriptors such as standard input that are read in
    /// sequence rather than by position: the ring takes an offset of -1 to mean
    /// the current one.
    pub(crate) fn read_buffered_at_cursor(&self, raw: RawFd, size: usize) -> ScheduledSource {
        let size = size.min(MAX_RW_COUNT);
        let source = self.new_source(
            raw,
            SourceType::Read(PollableStatus::NonPollable(DirectIo::Disabled), None),
            Some(self.buffered_read_stats()),
        );
        self.sys.read_buffered(&source, u64::MAX, size);
        ScheduledSource::new_raw(source, 0..size as u64)
    }

    fn buffered_read_stats(&self) -> &'static StatsCollection {
        const STATS: StatsCollection = StatsCollection {
            fulfilled: Some(|result, stats, op_count| {
                if let Ok(result) = result {
                    stats.file_buffered_reads += op_count;
                    stats.file_buffered_bytes_read += *result as u64 * op_count;
                }
            }),
            reused: None,
            latency: Some(|pre_lat, io_lat, post_lat, stats| {
                stats
                    .pre_reactor_io_scheduler_latency_us
                    .add(pre_lat.as_micros() as f64);
                stats.io_latency_us.add(io_lat.as_micros() as f64);
                stats
                    .post_reactor_io_scheduler_latency_us
                    .add(post_lat.as_micros() as f64)
            }),
        };
        const STATS_WITHOUT_LATENCY: StatsCollection = StatsCollection {
            latency: None,
            ..STATS
        };
        if self.record_io_latencies {
            &STATS
        } else {
            &STATS_WITHOUT_LATENCY
        }
    }

    pub(crate) fn fdatasync(&self, raw: RawFd) -> Source {
        #[cfg(test)]
        crate::sys::test_support::note_file_op("fdatasync");
        let source = self.new_source(raw, SourceType::FdataSync, None);
        self.sys.fdatasync(&source);
        source
    }

    pub(crate) fn fallocate(
        &self,
        raw: RawFd,
        position: u64,
        size: u64,
        flags: libc::c_int,
    ) -> Source {
        let source = self.new_source(raw, SourceType::Fallocate, None);
        self.sys.fallocate(&source, position, size, flags);
        source
    }

    pub(crate) fn truncate(&self, raw: RawFd, size: u64) -> impl Future<Output = Source> {
        #[cfg(test)]
        crate::sys::test_support::note_file_op("truncate");
        let source = self.new_source(raw, SourceType::Truncate, None);
        let waiter = self.sys.truncate(&source, size);

        async move {
            waiter.await;
            source
        }
    }

    pub(crate) fn rename(
        &self,
        old_path: NativePath,
        new_path: NativePath,
    ) -> impl Future<Output = Source> {
        let source = self.new_source(-1, SourceType::Rename(old_path, new_path), None);
        let waiter = self.sys.rename(&source);

        async move {
            waiter.await;
            source
        }
    }

    pub(crate) fn remove_file(&self, path: NativePath) -> impl Future<Output = Source> {
        let source = self.new_source(-1, SourceType::Remove(path), None);
        let waiter = self.sys.remove_file(&source);

        async move {
            waiter.await;
            source
        }
    }

    pub(crate) fn create_dir(
        &self,
        path: NativePath,
        mode: libc::c_int,
    ) -> impl Future<Output = Source> {
        let source = self.new_source(-1, SourceType::CreateDir(path), None);
        let waiter = self.sys.create_dir(&source, mode);

        async move {
            waiter.await;
            source
        }
    }

    pub(crate) fn run_blocking(
        &self,
        func: Box<dyn FnOnce() + Send + 'static>,
    ) -> impl Future<Output = Source> {
        let source = self.new_source(-1, SourceType::BlockingFn, None);
        let waiter = self.sys.run_blocking(&source, func);

        async move {
            waiter.await;
            source
        }
    }

    pub(crate) fn close(&self, raw: RawFd) -> Source {
        let source = self.new_source(
            raw,
            SourceType::Close,
            Some(&StatsCollection {
                fulfilled: Some(|result, stats, op_count| {
                    if result.is_ok() {
                        stats.files_closed += op_count
                    }
                }),
                reused: None,
                latency: None,
            }),
        );
        self.sys.close(&source);
        source
    }

    pub(crate) fn statx(&self, raw: RawFd) -> Source {
        let source = self.new_source(raw, SourceType::Statx(StatxStorage::new()), None);
        self.sys.statx_fd(&source);
        source
    }

    pub(crate) fn open_at(
        &self,
        dir: RawFd,
        path: NativePath,
        flags: libc::c_int,
        mode: libc::mode_t,
    ) -> Source {
        let source = self.new_source(
            dir,
            SourceType::Open(path),
            Some(&StatsCollection {
                fulfilled: Some(|result, stats, op_count| {
                    if result.is_ok() {
                        stats.files_opened += op_count
                    }
                }),
                reused: None,
                latency: None,
            }),
        );
        self.sys.open_at(&source, flags, mode);
        source
    }

    #[cfg(any(test, feature = "bench"))]
    pub(crate) fn nop(&self) -> Source {
        let source = self.new_source(-1, SourceType::Noop, None);
        self.sys.nop(&source);
        source
    }

    /// Registers a timer in the reactor.
    ///
    /// The returned handle stays valid for the timer's whole life, however
    /// many times it cascades between levels.
    ///
    /// A timer registered while a `Latency::Matters` queue runs is a latency
    /// timer, as I/O submitted then goes to the latency ring: its deadline
    /// preempts whatever holds the CPU when it comes due. A submission the
    /// kernel refuses while arming it is left for the next pass to report.
    ///
    /// A timer registered outside any queue's slice of this reactor's
    /// executor, such as by a waker the reactor runs in its pass, with no
    /// executor running on the thread, or during another executor's slice,
    /// would otherwise be classed by whichever queue ran last, and nothing
    /// tells whose task the waker wakes. So it is a latency timer if any
    /// latency queue exists: that costs a plain timer at most one preemption
    /// too many, where the other way a latency queue's timer would go
    /// unnoticed for a whole slice. A registration that cannot tell whether a
    /// slice runs is treated alike.
    pub(crate) fn insert_timer(&self, when: Instant, waker: Waker) -> TimerId {
        self.core.insert_timer(when, waker)
    }

    /// Deregisters a timer, handing back its waker if it had not fired.
    pub(crate) fn remove_timer(&self, id: TimerId) -> Option<Waker> {
        self.core.remove_timer(id)
    }

    /// Points a registered timer at `waker`, returning any displaced waker
    /// after releasing the timer wheel borrow.
    pub(crate) fn update_timer_waker(&self, id: TimerId, waker: &Waker) -> Option<Option<Waker>> {
        self.core.update_timer_waker(id, waker)
    }

    /// Whether a handle still names a registered timer.
    pub(crate) fn timer_exists(&self, id: TimerId) -> bool {
        self.core.timer_exists(id)
    }

    pub(crate) fn process_shared_channels_by_id(&self, id: u64) -> usize {
        let ready = {
            let mut channels = self.shared_channels.borrow_mut();
            let ready = channels.pending.remove(&id).unwrap_or_default();
            self.refresh_shared_channel_waiters(&channels);
            ready
        };
        let processed = ready.len();
        for waker in ready {
            wake!(waker);
        }
        processed
    }

    pub(crate) fn rush_dispatch(&self, source: &Source) -> io::Result<()> {
        self.sys.rush_dispatch(source, &mut 0)
    }

    /// Polls for I/O, but does not change any timer registration.
    ///
    /// This doesn't ever sleep, and does not touch the preemption timer.
    pub(crate) fn spin_poll_io(&self) -> io::Result<bool> {
        self.core.spin_poll()
    }

    /// Processes new events, blocking until the first event or the timeout.
    ///
    /// Delegates to [`CoreReactor::react`] over [`LinuxUringDriver`], running
    /// due timer and shared-channel wakers before draining `io_uring`
    /// completions and retrying on fired or deferred latency timers without
    /// parking twice.
    pub(crate) fn react(
        &self,
        timeout: impl Fn() -> Option<Duration>,
        may_sleep: bool,
    ) -> io::Result<bool> {
        self.core.react(timeout, may_sleep)
    }

    pub(crate) fn io_scheduler(&self) -> &Rc<IoScheduler> {
        &self.io_scheduler
    }
}

impl fmt::Debug for Reactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad("Reactor { .. }")
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        io::Write as _,
        os::unix::net::UnixStream,
        rc::Rc,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        task::{Wake, Waker},
        time::{Duration, Instant},
    };

    use super::*;

    thread_local! {
        static WAKE_ACTION: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    struct RunWakeAction;

    impl Wake for RunWakeAction {
        fn wake(self: Arc<Self>) {
            if let Some(action) = WAKE_ACTION.with(|cell| cell.borrow_mut().take()) {
                action();
            }
        }
    }

    struct FlagWaker(AtomicBool);

    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// Creates an executor with a `Latency::Matters` queue and returns both
    /// the executor (to keep it alive) and its reactor outside any running
    /// slice, matching the context in which `LocalExecutor::run` calls
    /// [`Reactor::react`].
    fn reactor_with_latency_queue() -> (crate::LocalExecutor, Rc<Reactor>) {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        let reactor = ex.run(async {
            crate::executor().create_task_queue(
                crate::Shares::default(),
                Latency::Matters(Duration::from_secs(10)),
                "latency",
            );
            crate::executor().reactor()
        });
        reactor.sys.install_eventfd();
        (ex, reactor)
    }

    /// Regression test (fails before the fix): when a waker woken during the
    /// post-sleep ring drain of a `Reactor::react` pass that returns
    /// `Ok(true)` registers a latency timer while `latency_ring` is mutably
    /// borrowed, `hasten_latency_timer` defers arming via
    /// `latency_timer_deferred`. `Reactor::react` must rerun a non-sleeping
    /// pass to arm that timer before returning, while preserving `Ok(true)`
    /// and `defer_next_react_recheck`.
    #[test]
    fn deferred_latency_timer_registered_during_park_is_armed_and_preserves_parked_result() {
        let (_ex, reactor) = reactor_with_latency_queue();
        let (writer, reader) = UnixStream::pair().unwrap();
        let source = Source::new(
            IoRequirements::default(),
            reader.as_raw_fd(),
            SourceType::PollAdd,
            None,
            None,
        );

        let waker_ran = Rc::new(Cell::new(false));
        let timer_id = Rc::new(Cell::new(None));
        WAKE_ACTION.with(|cell| {
            *cell.borrow_mut() = Some(Box::new({
                let reactor = Rc::clone(&reactor);
                let waker_ran = Rc::clone(&waker_ran);
                let timer_id = Rc::clone(&timer_id);
                move || {
                    waker_ran.set(true);
                    let id = reactor.insert_timer(
                        Instant::now() + Duration::from_millis(500),
                        Waker::noop().clone(),
                    );
                    assert!(id.is_latency());
                    timer_id.set(Some(id));
                }
            }));
        });
        let _clear_action = scopeguard::guard((), |()| {
            WAKE_ACTION.with(|cell| {
                let _ = cell.borrow_mut().take();
            });
        });

        source.add_waiter_single(&Waker::from(Arc::new(RunWakeAction)));
        reactor
            .sys
            .poll_ready(&source, common_flags() | read_flags());

        let setup_parked = reactor.react(|| None, false).unwrap();
        assert!(!setup_parked);
        assert!(source.result().is_none());

        let calls = Rc::new(Cell::new(0usize));
        let writer = Rc::new(RefCell::new(writer));
        let peer_connected: Rc<dyn Fn() -> bool> = Rc::new({
            let calls = Rc::clone(&calls);
            let writer = Rc::clone(&writer);
            move || {
                let n = calls.get() + 1;
                calls.set(n);
                if n == 2 {
                    writer.borrow_mut().write_all(b"x").unwrap();
                }
                false
            }
        });
        let ch_id = 9_999_001;
        reactor.wait_for_shared_channel_peer(ch_id, &peer_connected, Waker::noop());

        let parked = reactor
            .react(|| Some(Duration::from_secs(10)), true)
            .unwrap();

        reactor.stop_waiting_for_shared_channel_peer(ch_id);
        if let Some(id) = timer_id.take() {
            reactor.remove_timer(id);
        }

        assert!(waker_ran.get(), "post-sleep poll waker did not run");
        assert!(source.result().is_some(), "poll source did not complete");
        assert!(
            parked,
            "retry pass must not downgrade Ok(true) to Ok(false)"
        );
        assert!(
            reactor.sys.has_armed_latency_timer(),
            "deferred latency timer registered during park was not armed before react returned"
        );
        assert!(
            !reactor.sys.take_deferred_latency_timer(),
            "deferred latency timer flag was left set after react returned"
        );
        assert!(
            glommio_core::__private::reactor::defer_next_react_recheck(&reactor.core),
            "idle park must still set defer_next_react_recheck"
        );
    }

    /// Regression test (fails before the fix): when a waker woken during a
    /// `react(|| None, true)` park (matching `LocalExecutor::run`) defers a
    /// latency timer while `latency_ring` is borrowed, the retry pass wakes
    /// any already-due timer, consumes `latency_timer_deferred`, preserves
    /// `Ok(true)`, and does not park a second time for a distant timer.
    #[test]
    fn deferred_due_latency_timer_during_park_wakes_without_reparking() {
        let (_ex, reactor) = reactor_with_latency_queue();
        let (writer, reader) = UnixStream::pair().unwrap();
        let source = Source::new(
            IoRequirements::default(),
            reader.as_raw_fd(),
            SourceType::PollAdd,
            None,
            None,
        );

        let due_flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let distant_id = Rc::new(Cell::new(None));
        WAKE_ACTION.with(|cell| {
            *cell.borrow_mut() = Some(Box::new({
                let reactor = Rc::clone(&reactor);
                let due_flag = Arc::clone(&due_flag);
                let distant_id = Rc::clone(&distant_id);
                move || {
                    let now = Instant::now();
                    let due = reactor.insert_timer(now, Waker::from(due_flag));
                    assert!(due.is_latency());
                    let far =
                        reactor.insert_timer(now + Duration::from_secs(10), Waker::noop().clone());
                    assert!(far.is_latency());
                    distant_id.set(Some(far));
                }
            }));
        });
        let _clear_action = scopeguard::guard((), |()| {
            WAKE_ACTION.with(|cell| {
                let _ = cell.borrow_mut().take();
            });
        });

        source.add_waiter_single(&Waker::from(Arc::new(RunWakeAction)));
        reactor
            .sys
            .poll_ready(&source, common_flags() | read_flags());

        assert!(!reactor.react(|| None, false).unwrap());

        let calls = Rc::new(Cell::new(0usize));
        let writer = Rc::new(RefCell::new(writer));
        let peer_connected: Rc<dyn Fn() -> bool> = Rc::new({
            let calls = Rc::clone(&calls);
            let writer = Rc::clone(&writer);
            move || {
                let n = calls.get() + 1;
                calls.set(n);
                if n == 2 {
                    writer.borrow_mut().write_all(b"x").unwrap();
                }
                false
            }
        });
        let ch_id = 9_999_002;
        reactor.wait_for_shared_channel_peer(ch_id, &peer_connected, Waker::noop());

        let parks_before = reactor.park_count.get();
        let parked = reactor.react(|| None, true).unwrap();

        reactor.stop_waiting_for_shared_channel_peer(ch_id);
        if let Some(id) = distant_id.take() {
            reactor.remove_timer(id);
        }

        assert!(parked, "retry pass must preserve Ok(true)");
        assert_eq!(
            reactor.park_count.get() - parks_before,
            1,
            "retry pass must not park a second time"
        );
        assert!(
            due_flag.0.load(Ordering::Relaxed),
            "already-due deferred latency timer was not woken"
        );
        assert!(
            !reactor.sys.take_deferred_latency_timer(),
            "deferred latency timer flag was left set after react returned"
        );
        assert!(glommio_core::__private::reactor::defer_next_react_recheck(
            &reactor.core
        ));
    }

    /// Regression test (fails before the fix): when an armed latency timer
    /// `T1` fires during a park while an earlier-than-slice latency timer `T2`
    /// remains in the wheel, checking `latency_timer_fired()` before waking
    /// `T1` ensures `T1`'s waker registering a later latency timer `T3` cannot
    /// overwrite the fired slot and mask `T2`; the retry pass arms `T2` on the
    /// latency ring and preserves `Ok(true)`.
    #[test]
    fn latency_timer_fired_during_park_rearms_next_latency_timer() {
        let (_ex, reactor) = reactor_with_latency_queue();
        let t1_woken = Rc::new(Cell::new(false));
        let t3_id = Rc::new(Cell::new(None));
        let now = Instant::now();
        let t2_deadline = now + Duration::from_secs(5);
        let t3_deadline = now + Duration::from_secs(30);
        WAKE_ACTION.with(|cell| {
            *cell.borrow_mut() = Some(Box::new({
                let reactor = Rc::clone(&reactor);
                let t1_woken = Rc::clone(&t1_woken);
                let t3_id = Rc::clone(&t3_id);
                move || {
                    t1_woken.set(true);
                    let id = reactor.insert_timer(t3_deadline, Waker::noop().clone());
                    assert!(id.is_latency());
                    t3_id.set(Some(id));
                }
            }));
        });
        let _clear_action = scopeguard::guard((), |()| {
            WAKE_ACTION.with(|cell| {
                let _ = cell.borrow_mut().take();
            });
        });

        let t2 = reactor.insert_timer(t2_deadline, Waker::noop().clone());
        assert!(t2.is_latency());

        let calls = Rc::new(Cell::new(0usize));
        let peer_connected: Rc<dyn Fn() -> bool> = Rc::new({
            let reactor = Rc::clone(&reactor);
            let calls = Rc::clone(&calls);
            move || {
                let n = calls.get() + 1;
                calls.set(n);
                if n == 2 {
                    let t1_deadline = Instant::now() - Duration::from_millis(2);
                    let t1 =
                        reactor.insert_timer(t1_deadline, Waker::from(Arc::new(RunWakeAction)));
                    assert!(t1.is_latency());
                }
                false
            }
        });
        let ch_id = 9_999_003;
        reactor.wait_for_shared_channel_peer(ch_id, &peer_connected, Waker::noop());

        let parks_before = reactor.park_count.get();
        let parked = reactor
            .react(|| Some(Duration::from_secs(60)), true)
            .unwrap();

        reactor.stop_waiting_for_shared_channel_peer(ch_id);

        assert!(parked, "retry pass must preserve Ok(true)");
        assert_eq!(
            reactor.park_count.get() - parks_before,
            1,
            "retry pass must not park a second time"
        );
        assert!(t1_woken.get(), "T1 did not wake during/after park");
        assert!(
            !reactor.sys.latency_timer_fired(),
            "fired latency timer state was left uncleared"
        );
        let armed = reactor
            .sys
            .armed_latency_timer_deadline()
            .expect("latency timer for T2 must be armed after retry pass");
        let wheel_next = glommio_core::__private::reactor::next_latency_expiry(&reactor.core)
            .expect("T2 must remain the wheel's next latency expiry");
        assert_eq!(
            armed, wheel_next,
            "rearmed latency timer must match the wheel's next expiry (T2), not T3"
        );
        assert!(
            armed <= t2_deadline,
            "rearmed latency timer ({armed:?}) must not overshoot T2 ({t2_deadline:?}); T3 is \
             {t3_deadline:?}"
        );

        reactor.remove_timer(t2);
        if let Some(id) = t3_id.take() {
            reactor.remove_timer(id);
        }
    }

    #[test]
    fn add_shared_channel_waker_panic_on_clone_leaves_no_empty_slot_or_stale_flag() {
        use std::task::{RawWaker, RawWakerVTable};

        /// Builds a waker whose `clone` always panics.
        ///
        /// Soundness: the `RawWaker` carries a null data pointer that none of
        /// the vtable callbacks ever dereference, and `VTABLE` is `'static`.
        fn panicking_clone_waker() -> Waker {
            unsafe fn panic_clone(_: *const ()) -> RawWaker {
                panic!("waker clone panic");
            }
            unsafe fn noop(_: *const ()) {}
            static VTABLE: RawWakerVTable = RawWakerVTable::new(panic_clone, noop, noop, noop);
            unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
        }

        let bad_waker = panicking_clone_waker();

        let (_ex, reactor) = reactor_with_latency_queue();
        let ch_id = 9_999_101;
        assert!(!reactor.has_shared_channel_waiters.get());

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            reactor.add_shared_channel_waker(ch_id, &bad_waker);
        }));
        assert!(res.is_err());
        assert!(
            !reactor
                .shared_channels
                .borrow()
                .pending
                .contains_key(&ch_id),
            "panicking Waker::clone must not leave an empty SmallVec slot in pending"
        );
        assert!(
            !reactor.has_shared_channel_waiters.get(),
            "has_shared_channel_waiters must remain false after a panicking clone"
        );
    }

    /// Verifies `has_shared_channel_waiters` tracks connecting registrations,
    /// pending waker inserts and removals, and partial vs full drain passes.
    #[test]
    fn shared_channel_waiters_flag_tracks_insert_remove_and_drain_transitions() {
        let (_ex, reactor) = reactor_with_latency_queue();
        let ch_connect = 9_999_102;
        let ch_tmp = 9_999_103;

        assert!(!reactor.has_shared_channel_waiters.get());

        let connected = Rc::new(Cell::new(false));
        let peer_connected: Rc<dyn Fn() -> bool> = {
            let connected = Rc::clone(&connected);
            Rc::new(move || connected.get())
        };
        reactor.wait_for_shared_channel_peer(ch_connect, &peer_connected, Waker::noop());
        assert!(reactor.has_shared_channel_waiters.get());
        reactor.stop_waiting_for_shared_channel_peer(ch_connect);
        assert!(!reactor.has_shared_channel_waiters.get());

        reactor.add_shared_channel_waker(ch_tmp, Waker::noop());
        assert!(reactor.has_shared_channel_waiters.get());
        reactor.unregister_shared_channel(ch_tmp);
        assert!(!reactor.has_shared_channel_waiters.get());

        let ready_flag = Rc::new(Cell::new(true));
        let not_ready_flag = Rc::new(Cell::new(false));
        let ch_pending = reactor.register_shared_channel({
            let ready_flag = Rc::clone(&ready_flag);
            Box::new(move || usize::from(ready_flag.get()))
        });
        let ch_pending_not_ready = reactor.register_shared_channel({
            let not_ready_flag = Rc::clone(&not_ready_flag);
            Box::new(move || usize::from(not_ready_flag.get()))
        });
        reactor.add_shared_channel_waker(ch_pending, Waker::noop());
        reactor.add_shared_channel_waker(ch_pending_not_ready, Waker::noop());
        assert!(reactor.has_shared_channel_waiters.get());

        assert_eq!(reactor.process_shared_channels(), 1);
        assert!(
            reactor.has_shared_channel_waiters.get(),
            "flag must stay true while ch_pending_not_ready still waits"
        );

        not_ready_flag.set(true);
        assert_eq!(reactor.process_shared_channels(), 1);
        assert!(
            !reactor.has_shared_channel_waiters.get(),
            "flag must clear once all pending channels have been drained"
        );

        reactor.unregister_shared_channel(ch_pending);
        reactor.unregister_shared_channel(ch_pending_not_ready);
    }
}
