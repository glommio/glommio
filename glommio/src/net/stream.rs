//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use crate::{
    reactor::Reactor,
    sys::{self, Source, SourceType},
};
use futures_lite::ready;
use nix::sys::socket::MsgFlags;
use std::{
    cell::Cell,
    io::{self, IoSlice},
    mem::MaybeUninit,
    net::Shutdown,
    os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, RawFd},
    rc::{Rc, Weak},
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use crate::Result;

/// A receive buffer on loan to the kernel.
///
/// It lives in the `Source` until the completion arrives, so the read can
/// outlive the future that started it. An [`RxBuf`] opts in to completion
/// reads by handing its memory over in one of these from
/// [`take_kernel_buffer`](RxBuf::take_kernel_buffer), and gets it back in
/// [`restore_kernel_buffer`](RxBuf::restore_kernel_buffer).
pub struct OwnedRxBuf {
    memory: Vec<u8>,
}

impl std::fmt::Debug for OwnedRxBuf {
    /// Formats buffer metadata only without reading the backing slice bytes,
    /// which may be concurrently written by an in-flight `IORING_OP_RECV`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedRxBuf")
            .field("ptr", &self.memory.as_ptr())
            .field("len", &self.memory.len())
            .finish()
    }
}

impl OwnedRxBuf {
    /// Wraps memory to lend to the kernel.
    ///
    /// The kernel writes into `memory[..memory.len()]`, so the vector's
    /// length is what it may fill, not its capacity: `vec![0; 8192]` lends
    /// 8 KiB, `Vec::with_capacity(8192)` lends nothing.
    ///
    /// # Panics
    ///
    /// If `memory` is empty. A read into no room completes with 0 bytes,
    /// which is what the end of the stream looks like, so lending it would
    /// silently close a healthy connection.
    pub fn new(memory: Vec<u8>) -> Self {
        assert!(
            !memory.is_empty(),
            "an OwnedRxBuf needs a non-zero length: the kernel fills memory[..len], \
             and a read into no room looks like the end of the stream. \
             Use vec![0; size] rather than Vec::with_capacity(size)"
        );
        OwnedRxBuf { memory }
    }

    /// Takes the memory back, with whatever the kernel wrote at its start.
    ///
    /// How much it wrote arrives separately, through
    /// [`RxBuf::handle_result`].
    pub fn into_vec(self) -> Vec<u8> {
        self.memory
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut u8 {
        self.memory.as_mut_ptr()
    }

    pub(crate) fn len(&self) -> usize {
        self.memory.len()
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.memory
    }
}

/// Root trait for socket stream receive buffer
///
/// A stream reads from the socket into [`unfilled`](Self::unfilled), reports
/// how much arrived through [`handle_result`](Self::handle_result), and
/// serves the caller from what is buffered. Implement it, together with
/// [`Buffered`], to give [`TcpStream::buffered_with`] or
/// [`UnixStream::buffered_with`] a buffer of your own.
///
/// [`TcpStream::buffered_with`]: crate::net::TcpStream::buffered_with
/// [`UnixStream::buffered_with`]: crate::net::UnixStream::buffered_with
pub trait RxBuf {
    /// Moves up to `buf.len()` buffered bytes into `buf` and forgets them,
    /// returning how many.
    ///
    /// [`TcpStream`](crate::net::TcpStream) and
    /// [`UnixStream`](crate::net::UnixStream) read through
    /// [`as_bytes`](Self::as_bytes) and [`consume`](Self::consume) rather than
    /// calling this method, so overriding `read` is optional and is not
    /// invoked by streams.
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let avail = self.as_bytes();
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        self.consume(n);
        n
    }

    /// Copies up to `buf.len()` buffered bytes into `buf`, leaving them
    /// buffered, and returns how many.
    fn peek(&self, buf: &mut [u8]) -> usize;

    /// Whether nothing is buffered and unread.
    ///
    /// The stream reads from the socket only when this is true, so it must
    /// not count space handed out by [`unfilled`](Self::unfilled) until
    /// [`handle_result`](Self::handle_result) says it was filled.
    fn is_empty(&self) -> bool;

    /// Everything buffered and unread, without consuming it.
    fn as_bytes(&self) -> &[u8];

    /// Forgets up to the first `amt` buffered bytes.
    fn consume(&mut self, amt: usize);

    /// How much this buffer can hold. A read at least this large bypasses the
    /// buffer and goes straight to the socket.
    fn buffer_size(&self) -> usize;

    /// Records that the socket delivered `result` bytes at the start of the
    /// space last returned by [`unfilled`](Self::unfilled), or at the start
    /// of the buffer just given back to
    /// [`restore_kernel_buffer`](Self::restore_kernel_buffer).
    fn handle_result(&mut self, result: usize);

    /// The free space the next read from the socket lands in.
    ///
    /// Called before the read, which may then deliver nothing, so the space
    /// holds no data until [`handle_result`](Self::handle_result) says so. An
    /// empty slice reads nothing, which the stream takes for the end of the
    /// stream.
    fn unfilled(&mut self) -> &mut [u8];

    /// Lends the whole buffer to the kernel for a completion-based read.
    ///
    /// Called only when the buffer is empty. `None`, the default, keeps the
    /// readiness path; returning `Some` requires
    /// [`restore_kernel_buffer`](Self::restore_kernel_buffer) as well.
    fn take_kernel_buffer(&mut self) -> Option<OwnedRxBuf> {
        None
    }

    /// Takes the buffer back, with what the kernel wrote at its start. How
    /// many bytes that was arrives separately, through
    /// [`handle_result`](Self::handle_result), unless the read failed.
    fn restore_kernel_buffer(&mut self, buffer: OwnedRxBuf) {
        let _ = buffer;
        unreachable!(
            "restore_kernel_buffer called on an RxBuf that never lends its buffer out: \
             take_kernel_buffer and restore_kernel_buffer must be implemented together"
        )
    }
}

/// The receive buffer of a stream that has none, so every read goes straight
/// to the socket.
///
/// The default for [`TcpStream`](crate::net::TcpStream),
/// [`UnixStream`](crate::net::UnixStream) and their read halves, and nameable
/// so that generic code can spell out `TcpStream<NonBuffered>`.
#[derive(Debug, Default)]
pub struct NonBuffered;

impl RxBuf for NonBuffered {
    #[inline]
    fn read(&mut self, _buf: &mut [u8]) -> usize {
        0
    }

    #[inline]
    fn peek(&self, _buf: &mut [u8]) -> usize {
        0
    }

    #[inline]
    fn is_empty(&self) -> bool {
        true
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        &[]
    }

    #[inline]
    fn consume(&mut self, _amt: usize) {}

    #[inline]
    fn buffer_size(&self) -> usize {
        0
    }

    #[inline]
    fn handle_result(&mut self, _result: usize) {}

    #[inline]
    fn unfilled(&mut self) -> &mut [u8] {
        &mut []
    }
}

/// Trait for receive buffer implementations
pub trait Buffered: RxBuf {}

/// Non-shared fixed sized receive buffer allocated
/// when buffered stream is created
#[derive(Debug)]
pub struct Preallocated {
    buf: Vec<u8>,
    head: usize,
    tail: usize,
    cap: usize,
}

impl Preallocated {
    pub(crate) const DEFAULT_BUFFER_SIZE: usize = 8192;

    /// Creates a fixed sized receive buffer
    ///
    /// # Panics
    ///
    /// If `size` is zero. A buffer with no room cannot hold what it reads:
    /// a fill would read nothing and look like the end of the stream, and
    /// with a multishot receive no arrival would ever fit.
    pub fn new(size: usize) -> Self {
        assert!(size > 0, "a stream's receive buffer needs room");
        Self {
            buf: vec![0; size],
            tail: 0,
            head: 0,
            cap: size,
        }
    }
}

impl Default for Preallocated {
    fn default() -> Self {
        Self::new(Self::DEFAULT_BUFFER_SIZE)
    }
}

impl Preallocated {
    #[inline]
    fn len(&self) -> usize {
        self.tail - self.head
    }
}

impl Buffered for Preallocated {}

impl RxBuf for Preallocated {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let sz = std::cmp::min(self.len(), buf.len());
        if sz > 0 {
            buf[..sz].copy_from_slice(&self.buf[self.head..self.head + sz]);
            self.head += sz;
        }
        sz
    }

    #[inline]
    fn peek(&self, buf: &mut [u8]) -> usize {
        let sz = std::cmp::min(self.len(), buf.len());
        if sz > 0 {
            buf[..sz].copy_from_slice(&self.buf[self.head..self.head + sz]);
        }
        sz
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.head >= self.tail
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        &self.buf[self.head..self.tail]
    }

    #[inline]
    fn consume(&mut self, amt: usize) {
        self.head += std::cmp::min(self.len(), amt);
    }

    #[inline]
    fn buffer_size(&self) -> usize {
        self.cap
    }

    #[inline]
    fn handle_result(&mut self, result: usize) {
        self.tail += result;
    }

    #[inline]
    fn unfilled(&mut self) -> &mut [u8] {
        if self.len() == 0 {
            self.head = 0;
            self.tail = 0;
        }
        &mut self.buf[self.tail..]
    }

    fn take_kernel_buffer(&mut self) -> Option<OwnedRxBuf> {
        debug_assert!(
            self.is_empty(),
            "lending a buffer that still holds unread bytes would lose them"
        );
        self.head = 0;
        self.tail = 0;
        Some(OwnedRxBuf::new(std::mem::take(&mut self.buf)))
    }

    fn restore_kernel_buffer(&mut self, buffer: OwnedRxBuf) {
        self.buf = buffer.into_vec();
        self.head = 0;
        self.tail = 0;
    }
}

#[derive(Debug)]
struct Timeout {
    /// Reactor holding any registered timer, so dropping the timeout cancels
    /// it without preventing moves out of `NonBufferedStream` in `split`,
    /// `unsplit`, and `into_raw_fd`.
    reactor: Weak<Reactor>,

    /// Handle to the registered timer, minted by the reactor rather than by
    /// the caller. Present exactly while a timer is registered, and the only
    /// record that one is: a separate deadline would be a second copy of the
    /// same fact, free to disagree with this one.
    handle: Cell<Option<crate::timer::TimerId>>,

    /// What the caller asked for, independent of whether a timer is currently
    /// registered for it.
    timeout: Cell<Option<Duration>>,
}

impl Drop for Timeout {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.get_mut().take() {
            if let Some(reactor) = self.reactor.upgrade() {
                reactor.remove_timer(handle);
            }
        }
    }
}

impl Timeout {
    fn new(reactor: Weak<Reactor>) -> Self {
        Self::with_duration(reactor, None)
    }

    fn with_duration(reactor: Weak<Reactor>, timeout: Option<Duration>) -> Self {
        Self {
            reactor,
            handle: Cell::new(None),
            timeout: Cell::new(timeout),
        }
    }

    fn get(&self) -> Option<Duration> {
        self.timeout.get()
    }

    /// Updates the configured timeout duration.
    ///
    /// When the duration changes, any armed timer handle is taken and cancelled
    /// (including one that already fired before the task polled again), and if
    /// the timer was still live its waiter is woken so the next poll arms a
    /// fresh full duration from that poll or continues without a timer.
    /// Transitioning `None -> Some(_)` leaves no armed timer to cancel, so it
    /// applies to subsequent operations and does not retroactively wake a
    /// waiter parked without a timer. Callers should not invoke this with a
    /// changing duration on every poll inside a poll loop, as cancelling and
    /// waking the armed timer on every poll causes a busy spin.
    fn set(&self, dur: Option<Duration>) -> Result<()> {
        if let Some(dur) = dur.as_ref() {
            if dur.as_nanos() == 0 {
                return Err(io::Error::from_raw_os_error(libc::EINVAL).into());
            }
        }
        if self.timeout.replace(dur) != dur {
            if let Some(waker) = self.cancel_timer() {
                waker.wake();
            }
        }
        Ok(())
    }

    fn maybe_set_timer(&self, reactor: &Reactor, waker: &Waker) {
        if let Some(handle) = self.handle.get() {
            if let Some(displaced) = reactor.update_timer_waker(handle, waker) {
                drop(displaced);
                return;
            }
            self.handle.set(None);
        }
        if let Some(timeout) = self.timeout.get() {
            if let Some(deadline) = Instant::now().checked_add(timeout) {
                self.handle
                    .set(Some(reactor.insert_timer(deadline, waker.clone())));
            }
        }
    }

    /// Cancels any armed timer, upgrading the reactor handle only when one
    /// is actually registered. Returns the removed timer's waker, if any.
    fn cancel_timer(&self) -> Option<Waker> {
        if let Some(handle) = self.handle.take() {
            if let Some(reactor) = self.reactor.upgrade() {
                return reactor.remove_timer(handle);
            }
        }
        None
    }

    /// Cancels any armed timer on a reactor reference the caller already
    /// holds.
    fn cancel_timer_on(&self, reactor: &Reactor) {
        if let Some(handle) = self.handle.take() {
            reactor.remove_timer(handle);
        }
    }

    fn check(&self, reactor: &Reactor) -> io::Result<()> {
        if let Some(handle) = self.handle.get() {
            if !reactor.timer_exists(handle) {
                self.handle.take();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Operation timed out",
                ));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn handle(&self) -> Option<crate::timer::TimerId> {
        self.handle.get()
    }
}

/// RAII owner for a stream's active [`Source`].
///
/// Declared before the owned socket descriptor in [`NonBufferedStream`] and
/// [`GlommioStream`] so dropping a stream clears its waiters and queues an
/// `AsyncCancel` SQE before `close(fd)` runs without issuing a synchronous
/// `io_uring_enter` inside `Drop`. Queued cancellations batch onto the next
/// reactor pass (and are flushed once on [`LocalExecutor::run`](crate::LocalExecutor::run)
/// exit so peers observing EOF while the executor stays alive never stall).
///
/// Ownership-transferring transitions that keep the descriptor open across
/// executors or callers (`into_raw_fd`, `TcpStream::into_accepted`) call
/// [`Self::disarm_and_flush`], which flushes any queued cancellation
/// synchronously before releasing the raw descriptor. Non-closing transitions
/// (`release`, used on EOF, `buffered_with`, `poll_fill` buffer lending, or
/// replacing a completed source) record the dispatched queue in
/// `pending_flush` so an immediate subsequent [`Self::disarm_and_flush`] still
/// flushes the cancellation if no reactor pass ran in between.
#[derive(Debug)]
struct SourceDropGuard {
    source: Option<Source>,
    pending_flush: Option<crate::sys::ReactorQueue>,
    reactor: Weak<Reactor>,
}

impl SourceDropGuard {
    fn new(reactor: Weak<Reactor>) -> Self {
        Self {
            source: None,
            pending_flush: None,
            reactor,
        }
    }

    fn with_source(reactor: Weak<Reactor>, source: Option<Source>) -> Self {
        Self {
            source,
            pending_flush: None,
            reactor,
        }
    }

    fn as_ref(&self) -> Option<&Source> {
        self.source.as_ref()
    }

    fn is_none(&self) -> bool {
        self.source.is_none()
    }

    fn is_some(&self) -> bool {
        self.source.is_some()
    }

    /// Takes ownership of the wrapped source without scheduling a flush (used
    /// when a completion-based source has already finished and the caller needs
    /// to extract its buffer).
    fn take(&mut self) -> Option<Source> {
        self.source.take()
    }

    fn set(&mut self, source: Source) {
        self.release();
        self.source = Some(source);
    }

    fn set_opt(&mut self, source: Option<Source>) {
        self.release();
        self.source = source;
    }

    /// Lazily drops the held source without entering the kernel, letting the
    /// queued `AsyncCancel` batch with the next reactor pass while tracking the
    /// owning queue in case `into_raw_fd` / `into_accepted` runs before that
    /// pass.
    fn release(&mut self) {
        if let Some(source) = self.source.take() {
            source.clear_waiters();
            let queue = source.dispatched_queue();
            drop(source);
            if let Some(queue) = queue {
                if let Some(prev) = self.pending_flush.replace(queue) {
                    if !Rc::ptr_eq(&prev, self.pending_flush.as_ref().unwrap()) {
                        if let Some(reactor) = self.reactor.upgrade() {
                            let _ = reactor.flush_cancellations_for(&prev);
                        }
                    }
                }
            }
        }
    }

    /// Cancels any held source and synchronously flushes queued cancellations on
    /// its owning ring if they have not already been submitted by a reactor
    /// pass. Used on `into_raw_fd()` / `TcpStream::into_accepted()`.
    fn disarm_and_flush(&mut self) {
        self.release();
        if let Some(queue) = self.pending_flush.take() {
            let flushed = self
                .reactor
                .upgrade()
                .is_none_or(|reactor| reactor.flush_cancellations_for(&queue));
            if !flushed {
                self.pending_flush = Some(queue);
            }
        }
    }
}

impl Drop for SourceDropGuard {
    fn drop(&mut self) {
        if let Some(source) = self.source.take() {
            source.clear_waiters();
            drop(source);
        }
    }
}

#[derive(Debug)]
pub(crate) struct NonBufferedStream<S> {
    reactor: Weak<Reactor>,
    source_tx: SourceDropGuard,
    source_rx: SourceDropGuard,
    write_timeout: Timeout,
    read_timeout: Timeout,
    stream: S,
    rx_consecutive: Cell<bool>,
    tx_consecutive: bool,
    /// Set if a per-fd `PollMulti` terminated with `EINVAL`, falling back to
    /// oneshot `POLL_ADD` for this stream without disabling `PollMulti` on the
    /// rest of the reactor.
    rx_poll_multi_refused: bool,
    /// Last `PollMultiState::ready_gen` observed before an `EAGAIN` read.
    rx_seen_gen: Cell<u64>,
    /// True when a persistent `PollMulti` is armed and the last non-blocking
    /// `recv` returned `EAGAIN`, allowing subsequent polls to park without
    /// repeating a speculative `recvfrom` until `ready_gen` advances (or a
    /// peek or read shutdown clears it).
    rx_known_empty: Cell<bool>,
}

impl<S: AsRawFd> NonBufferedStream<S> {
    /// Yields once in userspace before a repeated direct-syscall receive fast
    /// path when the executor's preemption timer has fired, without arming
    /// `PollAdd`.
    ///
    /// Allows the first immediate receive after creation, a yield, or a
    /// blocking wait to proceed immediately so a task that already has data
    /// waiting is not delayed behind a busy neighbour, while any tight loop of
    /// back-to-back immediate receives yields as soon as preemption is due and
    /// still makes forward progress under `preempt_timer(Duration::ZERO)`.
    #[inline]
    pub(crate) fn maybe_yield_rx(&self, cx: &Context<'_>) -> bool {
        if self.rx_consecutive.get() && crate::executor::try_mark_yield_if_needed() {
            self.rx_consecutive.set(false);
            cx.waker().wake_by_ref();
            return true;
        }
        false
    }

    /// Yields once in userspace before a repeated direct-syscall send fast
    /// path when the executor's preemption timer has fired, without arming
    /// `PollAdd`.
    ///
    /// Allows the first immediate send after creation, a yield, or a blocking
    /// wait to proceed immediately, while any tight loop of back-to-back
    /// immediate sends yields as soon as preemption is due and still makes
    /// forward progress under `preempt_timer(Duration::ZERO)`.
    #[inline]
    pub(crate) fn maybe_yield_tx(&mut self, cx: &Context<'_>) -> bool {
        if self.tx_consecutive && crate::executor::try_mark_yield_if_needed() {
            self.tx_consecutive = false;
            cx.waker().wake_by_ref();
            return true;
        }
        false
    }
    pub(crate) fn try_peek(&self, buf: &mut [u8]) -> Option<io::Result<usize>> {
        super::yolo_peek(self.stream.as_raw_fd(), buf)
    }

    async fn peek_with_timeout(&self, buf: &mut [u8], timeout: &Timeout) -> io::Result<usize> {
        let reactor = self.reactor.upgrade().unwrap();
        timeout.check(&reactor)?;
        let source = reactor.recv(self.stream.as_raw_fd(), buf.len(), MsgFlags::MSG_PEEK);

        let sz = std::future::poll_fn(|cx| {
            if let Some(result) = source.result() {
                timeout.cancel_timer_on(&reactor);
                return Poll::Ready(result);
            }
            if let Err(err) = timeout.check(&reactor) {
                return Poll::Ready(Err(err));
            }
            source.add_waiter_single(cx.waker());
            timeout.maybe_set_timer(&reactor, cx.waker());
            Poll::Pending
        })
        .await?;
        match source.extract_source_type() {
            SourceType::SockRecv(mut src) => {
                if let Some(src) = src.take() {
                    buf[0..sz].copy_from_slice(&src.as_bytes()[0..sz]);
                } else {
                    assert_eq!(sz, 0);
                }
            }
            _ => unreachable!(),
        }
        Ok(sz)
    }

    /// Lazily releases any armed read-readiness source (such as a persistent
    /// `PollMulti`) and clears the cached empty-socket flag without entering
    /// the kernel. Used when the fd remains open; migrating the stream via
    /// `into_raw_fd` / `into_accepted` still flushes any pending cancel via
    /// [`SourceDropGuard::disarm_and_flush`].
    pub(crate) fn release_rx(&mut self) {
        self.source_rx.release();
        self.rx_known_empty.set(false);
    }

    /// One non-blocking `recv`; `None` when the socket has nothing.
    pub(crate) fn poll_read_speculative(&mut self, buf: &mut [u8]) -> Option<io::Result<usize>> {
        super::yolo_recv(self.stream.as_raw_fd(), buf)
    }

    /// One non-blocking `recv` into an uninitialized slice; `None` when the
    /// socket has nothing.
    pub(crate) fn poll_read_speculative_uninit(
        &mut self,
        buf: &mut [MaybeUninit<u8>],
    ) -> Option<io::Result<usize>> {
        super::yolo_recv_uninit(self.stream.as_raw_fd(), buf)
    }

    /// Speculates with a plain `recv` into an uninitialized buffer, arming a
    /// persistent `IORING_POLL_ADD_MULTI` on the first `EAGAIN` (falling back
    /// to oneshot `POLL_ADD` on kernels without multishot poll).
    ///
    /// While `PollMulti` stays armed, `rx_known_empty` is set only after a real
    /// `EAGAIN` (never on short reads) and cleared whenever `ready_gen`
    /// advances, avoiding repeated `EAGAIN` syscalls while waiting without
    /// missing already-queued bytes across control-message or OOB boundaries.
    ///
    /// Never passes `buf`'s pointer to an asynchronous `io_uring` submission,
    /// so cancelling or dropping the caller's future or reusing a different
    /// buffer on a later poll is trivially sound.
    ///
    /// Never writes uninitialized bytes into `buf`: on `Poll::Ready(Ok(n))`,
    /// `n <= buf.len()`, `buf[..n]` is initialized, and `buf[n..]` is left
    /// untouched.
    pub(crate) fn poll_read_uninit(
        &mut self,
        cx: &Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        if let Some(source) = self.source_rx.as_ref() {
            let poll_multi = match &*source.source_type() {
                SourceType::PollMulti(state) => Some((state.armed, state.ready_gen)),
                _ => None,
            };

            if let Some((armed, ready_gen)) = poll_multi {
                if armed {
                    if ready_gen != self.rx_seen_gen.get() {
                        self.rx_known_empty.set(false);
                    }
                    if self.rx_known_empty.get() {
                        self.rx_consecutive.set(false);
                        let reactor = self.reactor.upgrade().unwrap();
                        if let Err(err) = self.read_timeout.check(&reactor) {
                            if let Some(result) =
                                super::yolo_recv_uninit(self.stream.as_raw_fd(), buf)
                            {
                                self.read_timeout.cancel_timer();
                                self.rx_known_empty.set(false);
                                let n = poll_err!(result);
                                self.rx_consecutive.set(true);
                                if n == 0 {
                                    self.release_rx();
                                }
                                return Poll::Ready(Ok(n));
                            }
                            return Poll::Ready(Err(err));
                        }
                        source.add_waiter_single(cx.waker());
                        self.read_timeout.maybe_set_timer(&reactor, cx.waker());
                        return Poll::Pending;
                    }
                    if self.maybe_yield_rx(cx) {
                        return Poll::Pending;
                    }
                    let gen_before = ready_gen;
                    if let Some(result) = super::yolo_recv_uninit(self.stream.as_raw_fd(), buf) {
                        self.read_timeout.cancel_timer();
                        let n = match result {
                            Ok(n) => n,
                            Err(err) => {
                                self.rx_consecutive.set(false);
                                self.rx_known_empty.set(false);
                                return Poll::Ready(Err(err));
                            }
                        };
                        self.rx_consecutive.set(true);
                        if n == 0 {
                            self.release_rx();
                        }
                        return Poll::Ready(Ok(n));
                    }
                    self.rx_consecutive.set(false);
                    self.rx_seen_gen.set(gen_before);
                    self.rx_known_empty.set(true);
                    let reactor = self.reactor.upgrade().unwrap();
                    poll_err!(self.read_timeout.check(&reactor));
                    source.add_waiter_single(cx.waker());
                    self.read_timeout.maybe_set_timer(&reactor, cx.waker());
                    return Poll::Pending;
                }

                let refused = matches!(
                    source.result(),
                    Some(Err(err)) if err.raw_os_error() == Some(libc::EINVAL)
                );
                if refused {
                    self.rx_poll_multi_refused = true;
                }
                self.release_rx();
            }
        }

        let no_pending_poll = self
            .source_rx
            .as_ref()
            .map(|src| src.result().is_some())
            .unwrap_or(true);

        if no_pending_poll {
            if self.source_rx.is_none() && self.maybe_yield_rx(cx) {
                return Poll::Pending;
            }
            if let Some(result) = super::yolo_recv_uninit(self.stream.as_raw_fd(), buf) {
                self.release_rx();
                self.read_timeout.cancel_timer();
                self.rx_consecutive.set(true);
                let result = poll_err!(result);
                return Poll::Ready(Ok(result));
            }
        }
        self.rx_consecutive.set(false);

        let reactor = self.reactor.upgrade().unwrap();
        let reactor = reactor.as_ref();
        poll_err!(self.read_timeout.check(reactor));

        if no_pending_poll {
            if let Some(multi) = (!self.rx_poll_multi_refused)
                .then(|| reactor.poll_read_multi(self.stream.as_raw_fd()))
                .flatten()
            {
                self.source_rx.set(multi);
                self.rx_seen_gen.set(0);
                self.rx_known_empty.set(true);
            } else {
                self.source_rx
                    .set(reactor.poll_read_ready(self.stream.as_raw_fd()));
                self.rx_known_empty.set(false);
            }
        }

        let source = self.source_rx.as_ref().unwrap();
        source.add_waiter_single(cx.waker());
        self.read_timeout.maybe_set_timer(reactor, cx.waker());
        Poll::Pending
    }

    /// Initialized-buffer counterpart of [`poll_read_uninit`](Self::poll_read_uninit).
    ///
    /// Sound to cast `&mut [u8]` to `&mut [MaybeUninit<u8>]` because
    /// `poll_read_uninit` never writes uninitialized bytes into `buf`.
    pub(crate) fn poll_read(
        &mut self,
        cx: &Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let uninit = unsafe {
            std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<MaybeUninit<u8>>(), buf.len())
        };
        self.poll_read_uninit(cx, uninit)
    }

    /// Writes several buffers in one syscall.
    pub(crate) fn poll_write_vectored(
        &mut self,
        cx: &Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.source_tx.is_none() && self.maybe_yield_tx(cx) {
            return Poll::Pending;
        }
        if let Some(result) = super::yolo_sendv(self.stream.as_raw_fd(), bufs) {
            self.write_timeout.cancel_timer();
            self.source_tx.release();
            self.tx_consecutive = true;
            return Poll::Ready(result);
        }

        self.tx_consecutive = false;
        self.poll_write_ready(cx)
    }

    /// Registers interest in the socket becoming writable, shared by the
    /// scalar and vectored paths.
    fn poll_write_ready(&mut self, cx: &Context<'_>) -> Poll<io::Result<usize>> {
        let reactor = self.reactor.upgrade().unwrap();
        let reactor = reactor.as_ref();
        poll_err!(self.write_timeout.check(reactor));

        let no_pending_poll = self
            .source_tx
            .as_ref()
            .map(|src| src.result().is_some())
            .unwrap_or(true);

        if no_pending_poll {
            self.source_tx
                .set(reactor.poll_write_ready(self.stream.as_raw_fd()));
        }

        let source = self.source_tx.as_ref().unwrap();
        source.add_waiter_single(cx.waker());
        self.write_timeout.maybe_set_timer(reactor, cx.waker());
        Poll::Pending
    }

    /// Writes one buffer.
    ///
    /// Starts with `yolo_send`, because it is very likely to succeed. That
    /// could be a waste if the write already timed out since the last call,
    /// but giving it one last chance costs little.
    pub(crate) fn poll_write(&mut self, cx: &Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if self.source_tx.is_none() && self.maybe_yield_tx(cx) {
            return Poll::Pending;
        }
        if let Some(result) = super::yolo_send(self.stream.as_raw_fd(), buf) {
            self.write_timeout.cancel_timer();
            self.source_tx.release();
            self.tx_consecutive = true;
            return Poll::Ready(result);
        }

        self.tx_consecutive = false;
        self.poll_write_ready(cx)
    }

    pub(crate) fn poll_close(&mut self, _: &Context<'_>) -> Poll<io::Result<()>> {
        self.source_tx.release();
        self.write_timeout.cancel_timer();
        Poll::Ready(sys::shutdown(self.stream.as_raw_fd(), Shutdown::Write))
    }

    /// io_uring has support for shutdown now, but it is not in any released
    /// kernel. Even with my "let's use latest" policy it would be crazy to
    /// mandate a kernel that doesn't even exist. So in preparation for that
    /// we'll sync-emulate this but already on an async wrapper
    pub(crate) fn poll_shutdown(
        &self,
        _cx: &mut Context<'_>,
        how: Shutdown,
    ) -> Poll<io::Result<()>> {
        if matches!(how, Shutdown::Read | Shutdown::Both) {
            self.rx_known_empty.set(false);
        }
        Poll::Ready(sys::shutdown(self.stream.as_raw_fd(), how))
    }
}

#[derive(Debug)]
pub(crate) struct GlommioStream<S, B> {
    /// A completion-based read with the receive buffer lent to the kernel.
    /// Declared before `stream` so dropping mid-read clears waiters and queues
    /// its cancellation before `close(fd)`.
    rx_source: SourceDropGuard,
    /// The multishot receive a buffered stream arms for its lifetime, when
    /// the executor lends buffers. While it is armed every byte the socket
    /// produces lands in one of those buffers, so nothing here reads the
    /// socket directly. Declared before `stream` so drop clears waiters and
    /// queues its cancellation before `close(fd)`.
    rx_multi: SourceDropGuard,
    stream: NonBufferedStream<S>,
    rx_buf: B,
    rx_done: Cell<bool>,
    /// The multishot receive ran out of buffers with nothing on the socket.
    /// Re-arming it then would only run into the empty pool again, at once
    /// and on every pass, so the stream fills with plain reads until one
    /// returns data, and re-arms then.
    rx_multi_parked: bool,
}

impl<S> From<socket2::Socket> for GlommioStream<S, NonBuffered>
where
    S: AsRawFd + From<socket2::Socket> + Unpin,
{
    fn from(socket: socket2::Socket) -> Self {
        let reactor = Rc::downgrade(&crate::executor().reactor());
        let stream = NonBufferedStream {
            write_timeout: Timeout::new(reactor.clone()),
            read_timeout: Timeout::new(reactor.clone()),
            source_tx: SourceDropGuard::new(reactor.clone()),
            source_rx: SourceDropGuard::new(reactor.clone()),
            reactor: reactor.clone(),
            stream: socket.into(),
            rx_consecutive: Cell::new(false),
            tx_consecutive: false,
            rx_poll_multi_refused: false,
            rx_seen_gen: Cell::new(0),
            rx_known_empty: Cell::new(false),
        };
        GlommioStream {
            rx_source: SourceDropGuard::new(reactor.clone()),
            rx_multi: SourceDropGuard::new(reactor),
            stream,
            rx_buf: NonBuffered,
            rx_done: Cell::new(false),
            rx_multi_parked: false,
        }
    }
}

impl<S: AsRawFd> AsRawFd for GlommioStream<S, NonBuffered> {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.stream.as_raw_fd()
    }
}

impl<S> FromRawFd for GlommioStream<S, NonBuffered>
where
    S: AsRawFd + FromRawFd + From<socket2::Socket> + Unpin,
{
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
        let socket = socket2::Socket::from_raw_fd(fd);
        GlommioStream::from(socket)
    }
}

impl<S: AsRawFd> GlommioStream<S, NonBuffered> {
    pub(crate) fn buffered_with<B: Buffered>(mut self, rx_buf: B) -> GlommioStream<S, B> {
        self.stream.release_rx();
        let rx_multi = self.stream.reactor.upgrade().and_then(|reactor| {
            reactor.recv_multi(self.stream.stream.as_raw_fd(), rx_buf.buffer_size())
        });
        let reactor = self.stream.reactor.clone();
        GlommioStream {
            rx_source: self.rx_source,
            rx_multi: SourceDropGuard::with_source(reactor, rx_multi),
            stream: self.stream,
            rx_buf,
            rx_done: self.rx_done,
            rx_multi_parked: false,
        }
    }
}

impl<S: AsRawFd, B: RxBuf> GlommioStream<S, B> {
    /// Receives data on the socket from the remote address to which it is
    /// connected, without removing that data from the queue.
    ///
    /// On success, returns the number of bytes peeked.
    /// Successive calls return the same data. This is accomplished by passing
    /// `MSG_PEEK` as a flag to the underlying `recv` system call.
    ///
    /// With a multishot receive armed every byte the socket produces goes to
    /// a kernel buffer, so a peek on the socket itself would see the bytes
    /// behind the ones the request has taken or is about to, out of order.
    /// While the request is armed the socket is never touched: the peek
    /// serves what is queued, reaps what the kernel has posted, and
    /// otherwise waits on the request. A peek may return fewer bytes than
    /// asked for, so stopping at the queued ones is within its contract.
    /// Only a request the kernel has dropped leaves the socket to be peeked.
    ///
    /// Bytes already in the receive buffer come back without looking at the
    /// socket. Linux hands a pending socket error to a `MSG_PEEK` receive
    /// and clears it there, so peeking past buffered bytes would take an
    /// error that belongs to the read after them, which would then see a
    /// clean end of file.
    pub(crate) async fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.stream.rx_consecutive.get() && crate::executor().need_preempt() {
            self.stream.rx_consecutive.set(false);
            crate::executor().yield_if_needed().await;
        }
        let timeout =
            Timeout::with_duration(self.stream.reactor.clone(), self.stream.read_timeout.get());
        if let Some(source) = self.rx_source.as_ref() {
            let read = std::future::poll_fn(|cx| {
                if let Some(result) = source.result() {
                    timeout.cancel_timer();
                    return Poll::Ready(result);
                }
                let reactor = self.stream.reactor.upgrade().unwrap();
                if let Err(err) = timeout.check(&reactor) {
                    return Poll::Ready(Err(err));
                }
                source.add_waiter_unique(cx.waker());
                timeout.maybe_set_timer(&reactor, cx.waker());
                Poll::Pending
            })
            .await;
            self.stream.rx_consecutive.set(true);
            let read = read?;
            let len = read.min(buf.len());
            match &*source.source_type() {
                SourceType::SockRecvInto(Some(lent)) => {
                    buf[..len].copy_from_slice(&lent.as_bytes()[..len]);
                }
                _ => unreachable!("a completion read without its buffer"),
            }
            return Ok(len);
        }
        if let Some(multi) = self.rx_multi.as_ref() {
            let reactor = self.stream.reactor.upgrade().unwrap();
            let mut reaped = false;
            loop {
                let (pos, armed) = {
                    let mut pos = self.rx_buf.peek(buf);
                    let SourceType::RecvMulti(state) = &*multi.source_type() else {
                        unreachable!("rx_multi holds a multishot receive");
                    };
                    let buffers = state.buffers.borrow();
                    for arrival in &state.ready {
                        if pos == buf.len() {
                            break;
                        }
                        pos += arrival.copy_to(&buffers, arrival.taken, &mut buf[pos..]);
                    }
                    (pos, state.armed)
                };
                if pos > 0 {
                    timeout.cancel_timer_on(&reactor);
                    self.stream.rx_consecutive.set(true);
                    return Ok(pos);
                }
                if !armed {
                    if let Some(ended) = Self::final_result(multi) {
                        timeout.cancel_timer_on(&reactor);
                        self.stream.rx_consecutive.set(true);
                        return ended;
                    }
                    break;
                }
                if !reaped {
                    reaped = true;
                    if reactor.reap_socket_completions()? > 0 {
                        continue;
                    }
                }
                std::future::poll_fn(|cx| {
                    let settled = match &*multi.source_type() {
                        SourceType::RecvMulti(state) => state.queued() > 0 || !state.armed,
                        _ => unreachable!("rx_multi holds a multishot receive"),
                    };
                    if settled {
                        return Poll::Ready(Ok(()));
                    }
                    if let Err(err) = timeout.check(&reactor) {
                        return Poll::Ready(Err(err));
                    }
                    multi.add_waiter_unique(cx.waker());
                    timeout.maybe_set_timer(&reactor, cx.waker());
                    Poll::Pending
                })
                .await?;
                reaped = false;
            }
        }
        let pos = self.rx_buf.peek(buf);
        if pos > 0 || self.rx_done.get() {
            self.stream.rx_consecutive.set(true);
            return Ok(pos);
        }
        if let Some(result) = self.stream.try_peek(buf) {
            self.stream.rx_known_empty.set(false);
            self.stream.rx_consecutive.set(true);
            let len = result?;
            if len == 0 {
                self.rx_done.set(true);
            }
            return Ok(len);
        }
        self.stream.rx_consecutive.set(false);
        self.stream.rx_known_empty.set(false);
        let len = self.stream.peek_with_timeout(buf, &timeout).await?;
        if len == 0 {
            self.rx_done.set(true);
        }
        Ok(len)
    }

    /// How an ended multishot receive left the stream, when that is final:
    /// end of file, or an error the kernel took from the socket, which reads
    /// as a clean end of file once taken. `None` for the endings the read
    /// path re-arms after, running out of buffers, the reactor's throttle,
    /// or a refused flag, where the socket still holds whatever there is.
    /// The result stays on the request, for the read to report as well.
    fn final_result(multi: &Source) -> Option<io::Result<usize>> {
        let throttled = match &*multi.source_type() {
            SourceType::RecvMulti(state) => state.throttled,
            _ => unreachable!("rx_multi holds a multishot receive"),
        };
        match multi.result()? {
            Ok(0) => Some(Ok(0)),
            Ok(_) => None,
            Err(err) => match err.raw_os_error() {
                Some(libc::ENOBUFS | libc::EINVAL) => None,
                Some(libc::ECANCELED) if throttled => None,
                _ => Some(Err(err)),
            },
        }
    }

    /// Copies up to `buf.len()` already-buffered bytes from `self.rx_buf` into
    /// `buf`, advancing `self.rx_buf` via `consume` without modifying `RxBuf`.
    ///
    /// Never writes uninitialized bytes into `buf`; only `buf[..n]` is written.
    #[inline]
    fn read_from_rx_buf_uninit(&mut self, buf: &mut [MaybeUninit<u8>]) -> usize {
        drain_rx_buf_into_uninit(&mut self.rx_buf, buf)
    }

    /// Reads bytes directly into an uninitialized slice and returns the
    /// initialized prefix `&mut [u8]`.
    ///
    /// Sound because [`poll_read_uninit`](Self::poll_read_uninit) guarantees
    /// that on `Poll::Ready(Ok(n))`, `n <= buf.len()` and every byte in
    /// `buf[..n]` has been initialized, and `buf` is held exclusively for `'a`
    /// with the `poll_fn` borrow released before constructing the returned
    /// `&'a mut [u8]`.
    pub(crate) async fn read_uninit<'a>(
        &mut self,
        buf: &'a mut [MaybeUninit<u8>],
    ) -> io::Result<&'a mut [u8]> {
        let n = futures_lite::future::poll_fn(|cx| self.poll_read_uninit(cx, buf)).await?;
        assert!(n <= buf.len());
        Ok(unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), n) })
    }

    /// Reads bytes into an uninitialized slice without requiring caller
    /// zero-initialization.
    ///
    /// Short-circuits `buf.is_empty()` to `Poll::Ready(Ok(0))` without touching
    /// socket state, `rx_done`, or `rx_multi`. Never writes uninitialized bytes
    /// into `buf`: on `Poll::Ready(Ok(n))`, `n <= buf.len()` and `buf[..n]` is
    /// initialized while `buf[n..]` is left untouched.
    ///
    /// Preserves strict byte ordering (`rx_buf` -> `rx_multi`/`rx_source` ->
    /// socket) and never passes `buf`'s pointer to an asynchronous `io_uring`
    /// submission.
    #[inline]
    pub(crate) fn poll_read_uninit(
        &mut self,
        cx: &Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if !self.rx_buf.is_empty() {
            return Poll::Ready(Ok(self.read_from_rx_buf_uninit(buf)));
        }
        self.poll_read_uninit_empty(cx, buf)
    }

    /// Slow path of [`poll_read_uninit`](Self::poll_read_uninit) when
    /// `self.rx_buf` has no buffered bytes ready.
    fn poll_read_uninit_empty(
        &mut self,
        cx: &Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        if buf.len() >= self.rx_buf.buffer_size()
            && self.rx_source.is_none()
            && self.rx_multi.is_none()
            && !self.rx_multi_parked
        {
            return self.stream.poll_read_uninit(cx, buf);
        }
        if !self.rx_done.get() {
            if self.rx_multi.is_some() {
                return self.poll_read_multishot_uninit(cx, buf);
            }
            if self.rx_multi_parked
                && self.rx_source.is_none()
                && buf.len() >= self.rx_buf.buffer_size()
            {
                return self.poll_read_parked_uninit(cx, buf);
            }
            poll_err!(ready!(self.poll_replenish_buffer(cx)));
        }
        Poll::Ready(Ok(self.read_from_rx_buf_uninit(buf)))
    }

    /// Initialized-buffer counterpart of [`poll_read_uninit`](Self::poll_read_uninit).
    ///
    /// Sound to cast `&mut [u8]` to `&mut [MaybeUninit<u8>]` because
    /// `poll_read_uninit` never writes uninitialized bytes into `buf`.
    #[inline]
    pub(crate) fn poll_read(
        &mut self,
        cx: &Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let uninit = unsafe {
            std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<MaybeUninit<u8>>(), buf.len())
        };
        self.poll_read_uninit(cx, uninit)
    }

    /// Reads bytes directly into `buf`'s spare capacity, advancing its length
    /// without zero-initializing the spare region first.
    ///
    /// If `buf` has no spare capacity (`buf.len() == buf.capacity()`), reserves
    /// room for at least 64 additional bytes before reading so that
    /// `Poll::Ready(Ok(0))` unconditionally means end of stream. Pre-reserving
    /// capacity with [`Vec::reserve`] avoids reallocation on the hot path.
    pub(crate) fn poll_read_vec(
        &mut self,
        cx: &Context<'_>,
        buf: &mut Vec<u8>,
    ) -> Poll<io::Result<usize>> {
        if buf.len() == buf.capacity() {
            buf.reserve(64);
        }
        let spare = buf.spare_capacity_mut();
        let spare_len = spare.len();
        let n = ready!(self.poll_read_uninit(cx, spare))?;
        assert!(n <= spare_len);
        let new_len = buf.len() + n;
        unsafe {
            buf.set_len(new_len);
        }
        Poll::Ready(Ok(n))
    }

    /// Reads bytes directly into `buf`'s next writable uninitialized chunk and
    /// advances its write cursor.
    ///
    /// Re-queries `buf.chunk_mut()` on every poll, returns `Poll::Ready(Ok(0))`
    /// when no writable capacity remains, and advances only after `poll_read_uninit`
    /// initializes `n <= chunk_len` bytes.
    #[cfg(feature = "bytes")]
    pub(crate) fn poll_read_buf<T: bytes::BufMut + ?Sized>(
        &mut self,
        cx: &Context<'_>,
        buf: &mut T,
    ) -> Poll<io::Result<usize>> {
        if !buf.has_remaining_mut() {
            return Poll::Ready(Ok(0));
        }
        let dst = buf.chunk_mut();
        let chunk_len = dst.len();
        if chunk_len == 0 {
            return Poll::Ready(Ok(0));
        }
        let slice = unsafe {
            std::slice::from_raw_parts_mut(dst.as_mut_ptr().cast::<MaybeUninit<u8>>(), chunk_len)
        };
        let n = ready!(self.poll_read_uninit(cx, slice))?;
        assert!(n <= chunk_len);
        unsafe {
            buf.advance_mut(n);
        }
        Poll::Ready(Ok(n))
    }

    fn poll_replenish_buffer(&mut self, cx: &Context<'_>) -> Poll<io::Result<usize>> {
        debug_assert!(
            self.rx_multi.is_none(),
            "multishot streams replenish through poll_read_multishot_uninit or poll_fill_buf_multishot"
        );
        let result = if self.rx_multi_parked {
            poll_err!(ready!(self.poll_fill_parked(cx)))
        } else {
            let result = poll_err!(ready!(self.poll_fill(cx)));
            self.rx_buf.handle_result(result);
            result
        };
        if result == 0 {
            self.rx_done.set(true);
        }
        Poll::Ready(Ok(result))
    }

    /// Fills the receive buffer by a speculative `recv`, a completion read
    /// into the lent buffer, or readiness when the buffer cannot be lent.
    fn poll_fill(&mut self, cx: &Context<'_>) -> Poll<io::Result<usize>> {
        if let Some(source) = self.rx_source.as_ref() {
            let reactor = self.stream.reactor.upgrade().unwrap();
            let Some(result) = source.result() else {
                poll_err!(self.stream.read_timeout.check(&reactor));
                source.add_waiter_single(cx.waker());
                self.stream
                    .read_timeout
                    .maybe_set_timer(&reactor, cx.waker());
                return Poll::Pending;
            };
            self.stream.read_timeout.cancel_timer_on(&reactor);

            let source = self.rx_source.take().unwrap();
            match source.extract_source_type() {
                SourceType::SockRecvInto(Some(buffer)) => {
                    self.rx_buf.restore_kernel_buffer(buffer);
                }
                _ => unreachable!("a completion read came back without its buffer"),
            }

            return Poll::Ready(result);
        }

        if self.stream.maybe_yield_rx(cx) {
            return Poll::Pending;
        }

        if let Some(result) = self.stream.poll_read_speculative(self.rx_buf.unfilled()) {
            self.stream.rx_known_empty.set(false);
            self.stream.read_timeout.cancel_timer();
            self.stream.rx_consecutive.set(true);
            if matches!(result, Ok(0)) {
                self.stream.release_rx();
            }
            return Poll::Ready(result);
        }

        self.stream.rx_consecutive.set(false);

        match self.rx_buf.take_kernel_buffer() {
            Some(buffer) => {
                self.stream.release_rx();
                let reactor = self.stream.reactor.upgrade().unwrap();
                self.rx_source
                    .set(reactor.recv_into(self.stream.stream.as_raw_fd(), buffer));
                self.poll_fill(cx)
            }
            None => self.stream.poll_read(cx, self.rx_buf.unfilled()),
        }
    }

    /// Serves queued multishot arrivals into `buf` (staging through
    /// `self.rx_buf` when `buf` is smaller than `self.rx_buf`, or draining
    /// directly into `buf` otherwise), reaping the socket ring inline or
    /// waiting when nothing is queued yet.
    ///
    /// A request that ran out of buffers is counted for the IO stats. A
    /// plain multishot says so with `ENOBUFS`; a bundled one ends, without
    /// error, on the arrival that took the last buffer, which is the only
    /// way a bundled request ends with data and no error. A plain one that
    /// ends that way was cut off by a full completion queue instead, which
    /// more buffers would not help, so it is not counted. If the socket has
    /// nothing either after running out, the request is not re-armed into
    /// the empty pool but parked, and plain reads fill until data comes. A
    /// request the reactor cancelled for queueing more than this stream can
    /// take is re-armed once the queue is drained. The reactor reports a
    /// multishot receive's errno as the kernel gave it, so the throttle's
    /// cancellation arrives as `ECANCELED`, matched only on a request the
    /// reactor did throttle. A real `ETIMEDOUT`, from a TCP user or keepalive
    /// timeout, is the reader's even when it ends a request the throttle was
    /// about to cancel.
    ///
    /// Every `Poll::Ready` exit cancels the read timeout, which a wait before
    /// it may have armed.
    fn poll_read_multishot_uninit(
        &mut self,
        cx: &Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        let polled = self.poll_read_multishot_uninit_inner(cx, buf);
        if polled.is_ready() {
            self.stream.read_timeout.cancel_timer();
        }
        polled
    }

    /// Serves queued multishot arrivals into `buf`, staging through
    /// `self.rx_buf` when `buf` is smaller than the receive buffer so
    /// subsequent small reads stay in `self.rx_buf` without touching the
    /// arrival queue or recycling buffers on every read, and draining directly
    /// into `buf` when `buf` is at least as large as `self.rx_buf`.
    fn take_or_drain_multishot_uninit(&mut self, buf: &mut [MaybeUninit<u8>]) -> Option<usize> {
        if buf.len() < self.rx_buf.buffer_size() {
            let (taken, returned_any) = self.take_arrivals();
            if taken > 0 {
                self.maybe_proactive_rearm_multishot(returned_any);
                return Some(self.read_from_rx_buf_uninit(buf));
            }
            return None;
        }
        let (taken, returned_any) = self.drain_arrivals_uninit(buf);
        if taken > 0 {
            self.maybe_proactive_rearm_multishot(returned_any);
            return Some(taken);
        }
        None
    }

    fn poll_read_multishot_uninit_inner(
        &mut self,
        cx: &Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        if self.stream.maybe_yield_rx(cx) {
            return Poll::Pending;
        }
        if let Some(taken) = self.take_or_drain_multishot_uninit(buf) {
            self.stream.rx_consecutive.set(true);
            return Poll::Ready(Ok(taken));
        }
        let reactor = self.stream.reactor.upgrade().unwrap();
        let mut reaped = false;
        loop {
            let multi = self.rx_multi.as_ref().unwrap();
            let Some(result) = multi.result() else {
                if !reaped {
                    reaped = true;
                    if poll_err!(reactor.reap_socket_completions()) > 0 {
                        if let Some(taken) = self.take_or_drain_multishot_uninit(buf) {
                            self.stream.rx_consecutive.set(true);
                            return Poll::Ready(Ok(taken));
                        }
                        continue;
                    }
                }
                self.stream.rx_consecutive.set(false);
                poll_err!(self.stream.read_timeout.check(&reactor));
                multi.add_waiter_single(cx.waker());
                self.stream
                    .read_timeout
                    .maybe_set_timer(&reactor, cx.waker());
                return Poll::Pending;
            };
            let (was_bundled, was_throttled) = match &*multi.source_type() {
                SourceType::RecvMulti(state) => {
                    assert!(
                        state.ready.is_empty(),
                        "dropping rx_multi with unread arrivals queued"
                    );
                    (state.bundled, state.throttled)
                }
                _ => unreachable!("rx_multi holds a multishot receive"),
            };
            self.rx_multi.release();
            let exhausted = match result {
                Ok(0) => {
                    self.rx_done.set(true);
                    return Poll::Ready(Ok(0));
                }
                Ok(_) if was_bundled => true,
                Ok(_) => false,
                Err(err) if err.raw_os_error() == Some(libc::ENOBUFS) => true,
                Err(err) if was_throttled && err.raw_os_error() == Some(libc::ECANCELED) => false,
                Err(err) if err.raw_os_error() == Some(libc::EINVAL) => {
                    reactor.refuse_recv_multi(was_bundled);
                    if was_bundled {
                        self.rx_multi.set_opt(
                            reactor.recv_multi(
                                self.stream.stream.as_raw_fd(),
                                self.rx_buf.buffer_size(),
                            ),
                        );
                        if self.rx_multi.is_some() {
                            continue;
                        }
                    }
                    if buf.len() >= self.rx_buf.buffer_size() && self.rx_source.is_none() {
                        let n = poll_err!(ready!(self.stream.poll_read_uninit(cx, buf)));
                        if n == 0 {
                            self.rx_done.set(true);
                        }
                        return Poll::Ready(Ok(n));
                    }
                    let result = poll_err!(ready!(self.poll_fill(cx)));
                    if result == 0 {
                        self.rx_done.set(true);
                    }
                    self.rx_buf.handle_result(result);
                    return Poll::Ready(Ok(self.read_from_rx_buf_uninit(buf)));
                }
                Err(err) => return Poll::Ready(Err(err)),
            };
            if exhausted {
                reactor.note_recv_buffers_exhausted();
            }
            let fd = self.stream.stream.as_raw_fd();
            if let Some(result) = self.stream.poll_read_speculative_uninit(buf) {
                self.stream.rx_consecutive.set(true);
                let result = poll_err!(result);
                if result > 0 {
                    self.rx_multi
                        .set_opt(reactor.recv_multi(fd, self.rx_buf.buffer_size()));
                } else {
                    self.rx_done.set(true);
                }
                return Poll::Ready(Ok(result));
            }
            if exhausted {
                self.rx_multi_parked = true;
                if self.rx_source.is_none() && buf.len() >= self.rx_buf.buffer_size() {
                    return self.poll_read_parked_uninit(cx, buf);
                }
                let result = poll_err!(ready!(self.poll_fill_parked(cx)));
                if result == 0 {
                    self.rx_done.set(true);
                }
                return Poll::Ready(Ok(self.read_from_rx_buf_uninit(buf)));
            }
            match reactor.recv_multi(fd, self.rx_buf.buffer_size()) {
                Some(source) => self.rx_multi.set(source),
                None => {
                    if buf.len() >= self.rx_buf.buffer_size() && self.rx_source.is_none() {
                        let n = poll_err!(ready!(self.stream.poll_read_uninit(cx, buf)));
                        if n == 0 {
                            self.rx_done.set(true);
                        }
                        return Poll::Ready(Ok(n));
                    }
                    let result = poll_err!(ready!(self.poll_fill(cx)));
                    if result == 0 {
                        self.rx_done.set(true);
                    }
                    self.rx_buf.handle_result(result);
                    return Poll::Ready(Ok(self.read_from_rx_buf_uninit(buf)));
                }
            }
        }
    }

    /// Reads directly into `buf` while the multishot receive is parked for want
    /// of buffers and no completion read (`rx_source`) is in flight, unparking
    /// and re-arming multishot as soon as data arrives (or marking EOF on 0).
    fn poll_read_parked_uninit(
        &mut self,
        cx: &Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        let result = poll_err!(ready!(self.stream.poll_read_uninit(cx, buf)));
        self.rx_multi_parked = false;
        self.stream.release_rx();
        if result > 0 {
            if let Some(reactor) = self.stream.reactor.upgrade() {
                self.rx_multi.set_opt(
                    reactor.recv_multi(self.stream.stream.as_raw_fd(), self.rx_buf.buffer_size()),
                );
            }
        } else {
            self.rx_done.set(true);
        }
        Poll::Ready(Ok(result))
    }

    /// Fills by plain reads while the multishot receive is parked for want of
    /// buffers, and re-arms it as soon as one returns data, by which time the
    /// buffers other streams held may be back. Any result ends the parking:
    /// data re-arms, and end of file leaves nothing to re-arm.
    fn poll_fill_parked(&mut self, cx: &Context<'_>) -> Poll<io::Result<usize>> {
        let result = poll_err!(ready!(self.poll_fill(cx)));
        self.rx_multi_parked = false;
        self.stream.release_rx();
        if result > 0 {
            let reactor = self.stream.reactor.upgrade().unwrap();
            self.rx_multi.set_opt(
                reactor.recv_multi(self.stream.stream.as_raw_fd(), self.rx_buf.buffer_size()),
            );
        }
        self.rx_buf.handle_result(result);
        Poll::Ready(Ok(result))
    }

    /// Makes the armed multishot receive look as if the kernel had ended it
    /// with `err`, for a test of the fallback on kernels this one is not.
    #[cfg(test)]
    pub(crate) fn end_multishot_with(&self, err: io::Error, bundled: bool) {
        let source = self
            .rx_multi
            .as_ref()
            .expect("no multishot receive is armed");
        let mut inner = source.inner.borrow_mut();
        if let SourceType::RecvMulti(state) = &mut inner.source_type {
            state.armed = false;
            state.bundled = bundled;
        }
        inner.wakers.result = Some(Err(err));
    }

    /// Marks the armed multishot receive as cancelled by the reactor's
    /// throttle, as reaping an arrival past its ceiling does.
    #[cfg(test)]
    pub(crate) fn throttle_multishot(&self) {
        let source = self
            .rx_multi
            .as_ref()
            .expect("no multishot receive is armed");
        if let SourceType::RecvMulti(state) = &mut source.inner.borrow_mut().source_type {
            state.throttled = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn multishot_armed(&self) -> bool {
        self.rx_multi.is_some()
    }

    /// Whether a completion-based buffered receive (`rx_source`) is currently
    /// in flight.
    #[cfg(test)]
    pub(crate) fn rx_source_pending(&self) -> bool {
        self.rx_source.is_some()
    }

    /// Whether the multishot receive is parked for want of buffers.
    #[cfg(test)]
    pub(crate) fn multishot_parked(&self) -> bool {
        self.rx_multi_parked
    }

    /// Parks the multishot receive as running out of buffers would, with no
    /// plain read in flight yet.
    #[cfg(test)]
    pub(crate) fn park_multishot(&mut self) {
        self.rx_multi.release();
        self.rx_multi_parked = true;
    }

    /// Snapshot of queued multishot arrivals for tests:
    /// `(queued_bytes, unreturned_bids, front_returned_bids, arrival_count)`.
    #[cfg(test)]
    pub(crate) fn multishot_queue_snapshot(&self) -> (usize, Vec<u16>, usize, usize) {
        let Some(multi) = self.rx_multi.as_ref() else {
            return (0, Vec::new(), 0, 0);
        };
        let st = multi.source_type();
        let SourceType::RecvMulti(state) = &*st else {
            unreachable!("rx_multi holds a multishot receive");
        };
        let unreturned = state
            .ready
            .iter()
            .flat_map(|a| a.bids[a.returned_bids..].iter().copied())
            .collect();
        let front_returned = state.ready.front().map_or(0, |a| a.returned_bids);
        (
            state.queued(),
            unreturned,
            front_returned,
            state.ready.len(),
        )
    }

    /// Drains queued arrivals from `multi` directly into `out`, returning
    /// `(bytes_copied, returned_any_bids)`.
    ///
    /// Borrows `multi.source_type_mut()` and `state.buffers.borrow_mut()` once
    /// across the whole drain, recycles each completed buffer incrementally via
    /// [`Arrival::return_consumed_bids`], pops zero-byte arrivals cleanly, and
    /// issues at most one `Release` [`ProvidedBuffers::publish`] store. Runs no
    /// external trait or waker callbacks while borrows are held.
    fn drain_multi_into_uninit(multi: &Source, out: &mut [MaybeUninit<u8>]) -> (usize, bool) {
        let mut source_type = multi.source_type_mut();
        let SourceType::RecvMulti(state) = &mut *source_type else {
            unreachable!("rx_multi holds a multishot receive");
        };
        if state.ready.is_empty() {
            return (0, false);
        }
        let mut buffers = state.buffers.borrow_mut();
        let mut total = 0;
        let mut returned_any = false;
        while total < out.len() {
            let Some(arrival) = state.ready.front_mut() else {
                break;
            };
            if arrival.taken >= arrival.len {
                let mut arrival = state.ready.pop_front().unwrap();
                if arrival.return_consumed_bids(&mut buffers) {
                    returned_any = true;
                }
                continue;
            }
            let n = arrival.copy_to_uninit(&buffers, arrival.taken, &mut out[total..]);
            arrival.taken += n;
            state.queued_bytes -= n;
            total += n;
            if arrival.return_consumed_bids(&mut buffers) {
                returned_any = true;
            }
            if arrival.taken == arrival.len {
                state.ready.pop_front();
            }
        }
        if sys::RecvMultiState::pop_empty_front(&mut state.ready, &mut buffers) {
            returned_any = true;
        }
        if returned_any {
            buffers.publish();
        }
        (total, returned_any)
    }

    /// Drains queued multishot arrivals directly into `out`.
    fn drain_arrivals_uninit(&mut self, out: &mut [MaybeUninit<u8>]) -> (usize, bool) {
        let Some(multi) = self.rx_multi.as_ref() else {
            return (0, false);
        };
        Self::drain_multi_into_uninit(multi, out)
    }

    /// Proactively re-arms a disarmed multishot receive once draining has
    /// emptied `state.ready` and returned at least one buffer to the ring,
    /// provided the request ended in a re-armable state (`Ok(>0)`, `ENOBUFS`,
    /// or throttled `ECANCELED`).
    ///
    /// Leaves EOF (`Ok(0)`), `EINVAL`, and real socket errors intact for the
    /// next poll, and skips re-arming gracefully if the reactor is already
    /// gone. The `socket_ring_busy()` guard specifically avoids nested ring
    /// borrows during a single inline completion-wake read draining a terminal
    /// bundle, retaining the terminal `rx_multi` source so the next normal
    /// poll recovers and re-arms. Triggering a second read that enters
    /// recovery or creating new reactor sources during an active reactor pass
    /// remains unsupported, matching non-multishot streams.
    fn maybe_proactive_rearm_multishot(&mut self, returned_any: bool) {
        if !returned_any {
            return;
        }
        let Some(multi) = self.rx_multi.as_ref() else {
            return;
        };
        let (empty_and_disarmed, was_bundled, was_throttled) = match &*multi.source_type() {
            SourceType::RecvMulti(state) => (
                state.ready.is_empty() && !state.armed,
                state.bundled,
                state.throttled,
            ),
            _ => unreachable!("rx_multi holds a multishot receive"),
        };
        if !empty_and_disarmed {
            return;
        }
        let Some(result) = multi.result() else {
            return;
        };
        let exhausted = match result {
            Ok(n) if n > 0 => was_bundled,
            Err(err) if err.raw_os_error() == Some(libc::ENOBUFS) => true,
            Err(err) if was_throttled && err.raw_os_error() == Some(libc::ECANCELED) => false,
            _ => return,
        };
        let Some(reactor) = self.stream.reactor.upgrade() else {
            return;
        };
        if reactor.socket_ring_busy() {
            return;
        }
        let wanted = self.rx_buf.buffer_size();
        self.rx_multi.release();
        if exhausted {
            reactor.note_recv_buffers_exhausted();
        }
        self.rx_multi
            .set_opt(reactor.recv_multi(self.stream.stream.as_raw_fd(), wanted));
    }

    /// Moves queued arrivals into `self.rx_buf` until it is full or the queue
    /// is empty, returning `(bytes_copied, returned_any_bids)`.
    ///
    /// Releases all `RefCell` borrows on `rx_multi` and `ProvidedBuffers`
    /// before invoking `RxBuf::unfilled` or `RxBuf::handle_result`.
    fn take_arrivals(&mut self) -> (usize, bool) {
        let Some(multi) = self.rx_multi.as_ref() else {
            return (0, false);
        };
        let mut total = 0;
        let mut returned_any = false;
        loop {
            let room = self.rx_buf.unfilled();
            if room.is_empty() {
                break;
            }
            let room_uninit = unsafe {
                std::slice::from_raw_parts_mut(
                    room.as_mut_ptr().cast::<MaybeUninit<u8>>(),
                    room.len(),
                )
            };
            let (copied, returned) = Self::drain_multi_into_uninit(multi, room_uninit);
            returned_any |= returned;
            if copied == 0 {
                break;
            }
            self.rx_buf.handle_result(copied);
            total += copied;
        }
        (total, returned_any)
    }

    pub(crate) fn poll_write(&mut self, cx: &Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.stream.poll_write(cx, buf)
    }

    pub(crate) fn poll_write_vectored(
        &mut self,
        cx: &Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.stream.poll_write_vectored(cx, bufs)
    }

    /// Writes every byte of `bufs` in order until all buffers are sent or an
    /// error occurs.
    ///
    /// The contents of `bufs` are unspecified after this method returns. On
    /// error or cancellation, an unknown prefix of the bytes may have been
    /// written; this method is not cancel-safe.
    pub(crate) async fn write_all_vectored(&mut self, bufs: &mut [IoSlice<'_>]) -> io::Result<()> {
        write_all_vectored_with(bufs, |cx, slices| self.poll_write_vectored(cx, slices)).await
    }

    pub(crate) fn poll_flush(&self, _cx: &Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    pub(crate) fn poll_close(&mut self, cx: &Context<'_>) -> Poll<io::Result<()>> {
        self.stream.poll_close(cx)
    }

    pub(crate) fn poll_shutdown(
        &self,
        cx: &mut Context<'_>,
        how: Shutdown,
    ) -> Poll<io::Result<()>> {
        self.stream.poll_shutdown(cx, how)
    }

    pub(crate) fn set_write_timeout(&self, dur: Option<Duration>) -> Result<()> {
        self.stream.write_timeout.set(dur)
    }

    pub(crate) fn set_read_timeout(&self, dur: Option<Duration>) -> Result<()> {
        self.stream.read_timeout.set(dur)
    }

    pub(crate) fn write_timeout(&self) -> Option<Duration> {
        self.stream.write_timeout.get()
    }

    pub(crate) fn read_timeout(&self) -> Option<Duration> {
        self.stream.read_timeout.get()
    }

    #[cfg(test)]
    pub(crate) fn read_timeout_handle(&self) -> Option<crate::timer::TimerId> {
        self.stream.read_timeout.handle()
    }

    #[cfg(test)]
    pub(crate) fn write_timeout_handle(&self) -> Option<crate::timer::TimerId> {
        self.stream.write_timeout.handle()
    }

    pub(crate) fn stream(&self) -> &S {
        &self.stream.stream
    }
}

/// Where [`GlommioStream::poll_fill_buf`] serves its slice from once a
/// multishot receive has produced bytes or ended.
enum FillBufReady {
    /// Serve `self.rx_buf.as_bytes()` (either coalesced arrivals, speculative/
    /// fallback fill, or empty slice at EOF).
    RxBuf,
    /// Serve a zero-copy slice directly from `ProvidedBuffers::memory`.
    ///
    /// The pointer and length were validated by [`Arrival::contiguous_prefix`]
    /// against still-lent adjacent buffers owned by `self.rx_multi`.
    MultiSlice(*const u8, usize),
}

impl<S: AsRawFd, B: Buffered> GlommioStream<S, B> {
    /// Stays ready at end of stream, where a completion read would otherwise
    /// return `Pending` again.
    ///
    /// When a multishot receive is armed and `self.rx_buf` is empty, large
    /// contiguous arrivals are served directly from `ProvidedBuffers::memory`
    /// without copying through `self.rx_buf`, while multiple small
    /// non-contiguous arrivals are coalesced into `self.rx_buf`.
    pub(crate) fn poll_fill_buf(&mut self, cx: &Context<'_>) -> Poll<io::Result<&[u8]>> {
        if !self.rx_buf.is_empty() || self.rx_done.get() {
            return Poll::Ready(Ok(self.rx_buf.as_bytes()));
        }
        if self.rx_multi.is_some() {
            return self.poll_fill_buf_multishot(cx);
        }
        poll_err!(ready!(self.poll_replenish_buffer(cx)));
        Poll::Ready(Ok(self.rx_buf.as_bytes()))
    }

    /// Cancels `read_timeout` on every `Poll::Ready` exit and constructs the
    /// returned `&[u8]` slice.
    ///
    /// For [`FillBufReady::MultiSlice`], `ptr..ptr + len` lies within the
    /// single `alloc_zeroed` `ProvidedBuffers::memory` allocation kept alive
    /// by `self.rx_multi`'s `Rc<RefCell<ProvidedBuffers>>` for at least the
    /// lifetime of `&mut self`, every buffer in the range is `lent` so the
    /// kernel cannot write to it, all `RefCell` borrows were released before
    /// returning, and `&mut self` prevents `consume`, `poll_read*`, or `Drop`
    /// from giving those buffers back while the slice is live.
    fn poll_fill_buf_multishot(&mut self, cx: &Context<'_>) -> Poll<io::Result<&[u8]>> {
        let polled = self.poll_fill_buf_multishot_inner(cx);
        if polled.is_ready() {
            self.stream.read_timeout.cancel_timer();
        }
        match polled {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(FillBufReady::RxBuf)) => Poll::Ready(Ok(self.rx_buf.as_bytes())),
            Poll::Ready(Ok(FillBufReady::MultiSlice(ptr, len))) => {
                let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                Poll::Ready(Ok(slice))
            }
        }
    }

    /// Inspects `self.rx_multi`'s queued arrivals and either prepares a
    /// zero-copy [`FillBufReady::MultiSlice`] or coalesces multiple small
    /// arrivals into `self.rx_buf`.
    ///
    /// Reads `self.rx_buf.buffer_size()` before taking any `RefCell` borrow on
    /// `self.rx_multi` or `ProvidedBuffers` so a custom `RxBuf` cannot trigger
    /// nested borrows.
    fn try_prepare_fill_buf_multishot(&mut self) -> Option<FillBufReady> {
        let buf_size = self.rx_buf.buffer_size();
        let direct = {
            let multi = self.rx_multi.as_ref()?;
            let mut source_type = multi.source_type_mut();
            let SourceType::RecvMulti(state) = &mut *source_type else {
                unreachable!("rx_multi holds a multishot receive");
            };
            if state.ready.is_empty() {
                return None;
            }
            if state
                .ready
                .front()
                .is_some_and(|arrival| arrival.taken >= arrival.len)
            {
                let mut buffers = state.buffers.borrow_mut();
                if sys::RecvMultiState::pop_empty_front(&mut state.ready, &mut buffers) {
                    buffers.publish();
                }
            }
            let front = state.ready.front_mut()?;
            let buffers = state.buffers.borrow();
            let (ptr, contig) = front.contiguous_prefix(&buffers);
            let remaining = front.len - front.taken;
            let zero_copy = contig >= buf_size || (state.ready.len() == 1 && contig == remaining);
            zero_copy.then_some(FillBufReady::MultiSlice(ptr, contig))
        };
        if direct.is_some() {
            return direct;
        }
        let (taken, returned_any) = self.take_arrivals();
        if taken > 0 {
            self.maybe_proactive_rearm_multishot(returned_any);
            return Some(FillBufReady::RxBuf);
        }
        None
    }

    fn poll_fill_buf_multishot_inner(
        &mut self,
        cx: &Context<'_>,
    ) -> Poll<io::Result<FillBufReady>> {
        if self.stream.maybe_yield_rx(cx) {
            return Poll::Pending;
        }
        if let Some(action) = self.try_prepare_fill_buf_multishot() {
            self.stream.rx_consecutive.set(true);
            return Poll::Ready(Ok(action));
        }
        let reactor = self.stream.reactor.upgrade().unwrap();
        let mut reaped = false;
        loop {
            let multi = self.rx_multi.as_ref().unwrap();
            let Some(result) = multi.result() else {
                if !reaped {
                    reaped = true;
                    if poll_err!(reactor.reap_socket_completions()) > 0 {
                        if let Some(action) = self.try_prepare_fill_buf_multishot() {
                            self.stream.rx_consecutive.set(true);
                            return Poll::Ready(Ok(action));
                        }
                        continue;
                    }
                }
                self.stream.rx_consecutive.set(false);
                poll_err!(self.stream.read_timeout.check(&reactor));
                multi.add_waiter_single(cx.waker());
                self.stream
                    .read_timeout
                    .maybe_set_timer(&reactor, cx.waker());
                return Poll::Pending;
            };
            let (was_bundled, was_throttled) = match &*multi.source_type() {
                SourceType::RecvMulti(state) => {
                    assert!(
                        state.ready.is_empty(),
                        "dropping rx_multi with unread arrivals queued"
                    );
                    (state.bundled, state.throttled)
                }
                _ => unreachable!("rx_multi holds a multishot receive"),
            };
            self.rx_multi.release();
            let exhausted = match result {
                Ok(0) => {
                    self.rx_done.set(true);
                    return Poll::Ready(Ok(FillBufReady::RxBuf));
                }
                Ok(_) if was_bundled => true,
                Ok(_) => false,
                Err(err) if err.raw_os_error() == Some(libc::ENOBUFS) => true,
                Err(err) if was_throttled && err.raw_os_error() == Some(libc::ECANCELED) => false,
                Err(err) if err.raw_os_error() == Some(libc::EINVAL) => {
                    reactor.refuse_recv_multi(was_bundled);
                    if was_bundled {
                        self.rx_multi.set_opt(
                            reactor.recv_multi(
                                self.stream.stream.as_raw_fd(),
                                self.rx_buf.buffer_size(),
                            ),
                        );
                        if self.rx_multi.is_some() {
                            continue;
                        }
                    }
                    let result = poll_err!(ready!(self.poll_fill(cx)));
                    if result == 0 {
                        self.rx_done.set(true);
                    }
                    self.rx_buf.handle_result(result);
                    return Poll::Ready(Ok(FillBufReady::RxBuf));
                }
                Err(err) => return Poll::Ready(Err(err)),
            };
            if exhausted {
                reactor.note_recv_buffers_exhausted();
            }
            let fd = self.stream.stream.as_raw_fd();
            if let Some(result) = self.stream.poll_read_speculative(self.rx_buf.unfilled()) {
                self.stream.rx_consecutive.set(true);
                let result = poll_err!(result);
                if result > 0 {
                    self.rx_multi
                        .set_opt(reactor.recv_multi(fd, self.rx_buf.buffer_size()));
                } else {
                    self.rx_done.set(true);
                }
                self.rx_buf.handle_result(result);
                return Poll::Ready(Ok(FillBufReady::RxBuf));
            }
            if exhausted {
                self.rx_multi_parked = true;
                let result = poll_err!(ready!(self.poll_fill_parked(cx)));
                if result == 0 {
                    self.rx_done.set(true);
                }
                return Poll::Ready(Ok(FillBufReady::RxBuf));
            }
            match reactor.recv_multi(fd, self.rx_buf.buffer_size()) {
                Some(source) => self.rx_multi.set(source),
                None => {
                    let result = poll_err!(ready!(self.poll_fill(cx)));
                    if result == 0 {
                        self.rx_done.set(true);
                    }
                    self.rx_buf.handle_result(result);
                    return Poll::Ready(Ok(FillBufReady::RxBuf));
                }
            }
        }
    }

    /// Consumes up to `amt` buffered bytes.
    ///
    /// When `self.rx_buf` holds unread bytes, consumes solely from `self.rx_buf`
    /// without spilling an oversized `amt` into `self.rx_multi`'s queue.
    /// Otherwise advances `self.rx_multi`'s queued arrivals, incrementally
    /// returning completed buffers to the kernel ring with a single `publish`
    /// and proactively re-arming if the request ended in a re-armable state.
    pub(crate) fn consume(&mut self, amt: usize) {
        if amt == 0 {
            return;
        }
        if !self.rx_buf.is_empty() {
            self.rx_buf.consume(amt);
            return;
        }
        let Some(multi) = self.rx_multi.as_ref() else {
            return;
        };
        let returned_any = {
            let mut source_type = multi.source_type_mut();
            let SourceType::RecvMulti(state) = &mut *source_type else {
                unreachable!("rx_multi holds a multishot receive");
            };
            if state.ready.is_empty() {
                return;
            }
            let mut buffers = state.buffers.borrow_mut();
            let mut left = amt;
            let mut returned_any = false;
            while left > 0 {
                let Some(arrival) = state.ready.front_mut() else {
                    break;
                };
                let avail = arrival.len - arrival.taken;
                if avail == 0 {
                    let mut arrival = state.ready.pop_front().unwrap();
                    if arrival.return_consumed_bids(&mut buffers) {
                        returned_any = true;
                    }
                    continue;
                }
                let step = avail.min(left);
                arrival.taken += step;
                state.queued_bytes -= step;
                left -= step;
                if arrival.return_consumed_bids(&mut buffers) {
                    returned_any = true;
                }
                if arrival.taken == arrival.len {
                    state.ready.pop_front();
                }
            }
            if sys::RecvMultiState::pop_empty_front(&mut state.ready, &mut buffers) {
                returned_any = true;
            }
            if returned_any {
                buffers.publish();
            }
            returned_any
        };
        self.maybe_proactive_rearm_multishot(returned_any);
    }
}

impl<S: AsRawFd> NonBufferedStream<S> {
    /// Splits into a receiving and a sending stream over one shared socket.
    ///
    /// The receiving side keeps the read readiness source and the read
    /// timeout, the sending side keeps the write readiness source and the
    /// write timeout. Each side gets an unarmed timeout for the direction it
    /// does not own, so both remain complete streams.
    fn split(self) -> (NonBufferedStream<Rc<S>>, NonBufferedStream<Rc<S>>) {
        let stream = Rc::new(self.stream);
        let rx = NonBufferedStream {
            reactor: self.reactor.clone(),
            stream: stream.clone(),
            source_tx: SourceDropGuard::new(self.reactor.clone()),
            source_rx: self.source_rx,
            write_timeout: Timeout::new(self.reactor.clone()),
            read_timeout: self.read_timeout,
            rx_consecutive: Cell::new(self.rx_consecutive.get()),
            tx_consecutive: false,
            rx_poll_multi_refused: self.rx_poll_multi_refused,
            rx_seen_gen: Cell::new(self.rx_seen_gen.get()),
            rx_known_empty: Cell::new(self.rx_known_empty.get()),
        };
        let tx = NonBufferedStream {
            reactor: self.reactor.clone(),
            stream,
            source_tx: self.source_tx,
            source_rx: SourceDropGuard::new(self.reactor.clone()),
            write_timeout: self.write_timeout,
            read_timeout: Timeout::new(self.reactor),
            rx_consecutive: Cell::new(false),
            tx_consecutive: self.tx_consecutive,
            rx_poll_multi_refused: false,
            rx_seen_gen: Cell::new(0),
            rx_known_empty: Cell::new(false),
        };
        (rx, tx)
    }
}

impl<S: AsRawFd> NonBufferedStream<Rc<S>> {
    /// Whether two halves came from the same [`split`](Self::split) and are
    /// the socket's only owners, which is what `unsplit` needs.
    fn is_pair(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.stream, &other.stream) && Rc::strong_count(&self.stream) == 2
    }

    /// Reassembles the stream `split` took apart. The caller has checked
    /// [`is_pair`](Self::is_pair).
    fn unsplit(rx: Self, tx: Self) -> NonBufferedStream<S> {
        rx.write_timeout.cancel_timer();
        tx.read_timeout.cancel_timer();
        drop(tx.stream);
        let stream = Rc::try_unwrap(rx.stream)
            .unwrap_or_else(|_| unreachable!("a split pair has exactly two owners"));
        NonBufferedStream {
            reactor: rx.reactor,
            stream,
            source_tx: tx.source_tx,
            source_rx: rx.source_rx,
            write_timeout: tx.write_timeout,
            read_timeout: rx.read_timeout,
            rx_consecutive: rx.rx_consecutive,
            tx_consecutive: tx.tx_consecutive,
            rx_poll_multi_refused: rx.rx_poll_multi_refused,
            rx_seen_gen: rx.rx_seen_gen,
            rx_known_empty: rx.rx_known_empty,
        }
    }
}

/// The two halves [`GlommioStream::split`] produces: the read half keeps the
/// receive buffer, the write half never has one.
pub(crate) type SplitPair<S, B> = (GlommioStream<Rc<S>, B>, GlommioStream<Rc<S>, NonBuffered>);

impl<S: AsRawFd, B: RxBuf> GlommioStream<S, B> {
    /// Splits into a read half, which keeps the receive buffer, and a write
    /// half over the same socket.
    pub(crate) fn split(self) -> SplitPair<S, B> {
        let reactor = self.stream.reactor.clone();
        let (rx, tx) = self.stream.split();
        (
            GlommioStream {
                rx_source: self.rx_source,
                rx_multi: self.rx_multi,
                stream: rx,
                rx_buf: self.rx_buf,
                rx_done: self.rx_done,
                rx_multi_parked: self.rx_multi_parked,
            },
            GlommioStream {
                rx_source: SourceDropGuard::new(reactor.clone()),
                rx_multi: SourceDropGuard::new(reactor),
                stream: tx,
                rx_buf: NonBuffered,
                rx_done: Cell::new(false),
                rx_multi_parked: false,
            },
        )
    }
}

impl<S: AsRawFd, B: RxBuf> GlommioStream<Rc<S>, B> {
    /// Puts a split pair back together, or hands both halves back when they
    /// do not belong to the same stream.
    #[allow(
        clippy::result_large_err,
        reason = "the halves go back to the caller, who still owns the socket through them"
    )]
    pub(crate) fn unsplit(
        rx: Self,
        tx: GlommioStream<Rc<S>, NonBuffered>,
    ) -> std::result::Result<GlommioStream<S, B>, SplitPair<S, B>> {
        if !rx.stream.is_pair(&tx.stream) {
            return Err((rx, tx));
        }
        Ok(GlommioStream {
            rx_source: rx.rx_source,
            rx_multi: rx.rx_multi,
            stream: NonBufferedStream::unsplit(rx.stream, tx.stream),
            rx_buf: rx.rx_buf,
            rx_done: rx.rx_done,
            rx_multi_parked: rx.rx_multi_parked,
        })
    }
}

impl<S: AsRawFd + IntoRawFd> NonBufferedStream<S> {
    /// Extracts the raw file descriptor, cleaning up glommio state
    /// but keeping the fd open.
    fn into_raw_fd(mut self) -> RawFd {
        self.source_tx.disarm_and_flush();
        self.source_rx.disarm_and_flush();
        self.rx_known_empty.set(false);
        self.write_timeout.cancel_timer();
        self.read_timeout.cancel_timer();
        self.stream.into_raw_fd()
    }
}

impl<S: AsRawFd + IntoRawFd> GlommioStream<S, NonBuffered> {
    /// Extracts the raw file descriptor, cleaning up glommio state
    /// but keeping the fd open.
    pub(crate) fn into_raw_fd(mut self) -> RawFd {
        self.rx_source.disarm_and_flush();
        self.rx_multi.disarm_and_flush();
        self.stream.into_raw_fd()
    }
}

/// Copies up to `min(src.len(), dst.len())` initialized bytes from `src` into
/// `dst` and returns how many bytes were initialized.
///
/// Sound because `src` and `dst` are disjoint Rust references, `n <= src.len()`
/// and `n <= dst.len()`, and `MaybeUninit<u8>` has the same layout as `u8`.
/// Only `dst[..n]` is written; `dst[n..]` is left untouched.
#[inline]
fn copy_slice_to_uninit(src: &[u8], dst: &mut [MaybeUninit<u8>]) -> usize {
    let n = src.len().min(dst.len());
    if n > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst.as_mut_ptr().cast::<u8>(), n);
        }
    }
    n
}

/// Copies up to `dst.len()` already-buffered bytes from `rx_buf` into `dst`,
/// advancing `rx_buf` via `consume` without modifying `RxBuf`.
///
/// Never writes uninitialized bytes into `dst`; only `dst[..n]` is written.
#[inline]
fn drain_rx_buf_into_uninit<B: RxBuf>(rx_buf: &mut B, dst: &mut [MaybeUninit<u8>]) -> usize {
    if dst.is_empty() {
        return 0;
    }
    let n = copy_slice_to_uninit(rx_buf.as_bytes(), dst);
    if n > 0 {
        rx_buf.consume(n);
    }
    n
}

/// Loops `poll_write` over `bufs`, advancing the slice cursors in place via
/// [`IoSlice::advance_slices`] until every byte is written or an error occurs.
///
/// Empty slices are skipped up front and after each partial write; an input
/// containing no bytes returns `Ok(())` without invoking `poll_write`.
/// `Interrupted` errors are retried, and `Ok(0)` while bytes remain returns
/// [`io::ErrorKind::WriteZero`].
async fn write_all_vectored_with<F>(
    mut bufs: &mut [IoSlice<'_>],
    mut poll_write: F,
) -> io::Result<()>
where
    F: FnMut(&mut Context<'_>, &[IoSlice<'_>]) -> Poll<io::Result<usize>>,
{
    IoSlice::advance_slices(&mut bufs, 0);
    while !bufs.is_empty() {
        match std::future::poll_fn(|cx| poll_write(cx, bufs)).await {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(written) => IoSlice::advance_slices(&mut bufs, written),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::write_all_vectored_with;
    use std::{
        io::{self, IoSlice},
        task::Poll,
    };

    #[test]
    fn write_all_vectored_skips_empty_inputs_without_polling() {
        futures_lite::future::block_on(async {
            let mut calls = 0usize;
            let mut empty: [IoSlice<'_>; 0] = [];
            write_all_vectored_with(&mut empty, |_, _| {
                calls += 1;
                Poll::Ready(Ok(0))
            })
            .await
            .unwrap();
            assert_eq!(calls, 0);

            let mut all_empty = [IoSlice::new(&[]), IoSlice::new(&[]), IoSlice::new(&[])];
            write_all_vectored_with(&mut all_empty, |_, _| {
                calls += 1;
                Poll::Ready(Ok(0))
            })
            .await
            .unwrap();
            assert_eq!(calls, 0);
        });
    }

    #[test]
    fn write_all_vectored_returns_write_zero_when_bytes_remain() {
        futures_lite::future::block_on(async {
            let mut bufs = [IoSlice::new(b"hello"), IoSlice::new(b"world")];
            let mut step = 0usize;
            let err = write_all_vectored_with(&mut bufs, |_, _| {
                step += 1;
                if step == 1 {
                    Poll::Ready(Ok(3))
                } else {
                    Poll::Ready(Ok(0))
                }
            })
            .await
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::WriteZero);
            assert_eq!(step, 2);
        });
    }

    #[test]
    fn write_all_vectored_retries_interrupted_and_advances_across_empties() {
        futures_lite::future::block_on(async {
            let mut bufs = [
                IoSlice::new(&[]),
                IoSlice::new(b"ab"),
                IoSlice::new(&[]),
                IoSlice::new(b"cdef"),
                IoSlice::new(&[]),
            ];
            let mut out = Vec::new();
            let mut step = 0usize;
            write_all_vectored_with(&mut bufs, |_, slices| {
                step += 1;
                if step == 2 {
                    return Poll::Ready(Err(io::Error::from(io::ErrorKind::Interrupted)));
                }
                let take = 2usize;
                let mut left = take;
                for s in slices {
                    let n = s.len().min(left);
                    out.extend_from_slice(&s[..n]);
                    left -= n;
                    if left == 0 {
                        break;
                    }
                }
                Poll::Ready(Ok(take - left))
            })
            .await
            .unwrap();
            assert_eq!(out, b"abcdef");
            assert_eq!(step, 4);
        });
    }

    /// Exercises the production `drain_rx_buf_into_uninit` /
    /// `copy_slice_to_uninit` copy path, slice provenance, `Vec` spare-capacity
    /// advancement, initialized-slice delegation, and optional `bytes::BufMut`
    /// patterns across zero-length, partial, full, and uninitialized-tail
    /// buffers (runnable under Miri).
    #[test]
    fn maybe_uninit_rx_buf_copy_and_slice_provenance() {
        use super::{copy_slice_to_uninit, drain_rx_buf_into_uninit, Preallocated, RxBuf};
        use std::mem::MaybeUninit;

        let mut direct_dst = [MaybeUninit::new(0x77u8); 8];
        let copied = copy_slice_to_uninit(b"abc", &mut direct_dst);
        assert_eq!(copied, 3);
        let init = unsafe { std::slice::from_raw_parts(direct_dst.as_ptr().cast::<u8>(), copied) };
        assert_eq!(init, b"abc");
        for tail in &direct_dst[copied..] {
            assert_eq!(unsafe { tail.assume_init() }, 0x77);
        }

        let mut rx = Preallocated::new(32);
        let src = b"glommio-uninit-miri";
        rx.unfilled()[..src.len()].copy_from_slice(src);
        rx.handle_result(src.len());

        let mut empty: [MaybeUninit<u8>; 0] = [];
        assert_eq!(drain_rx_buf_into_uninit(&mut rx, &mut empty), 0);
        assert_eq!(rx.as_bytes(), src);

        let mut partial = [MaybeUninit::<u8>::uninit(); 7];
        let n = drain_rx_buf_into_uninit(&mut rx, &mut partial);
        assert_eq!(n, 7);
        let init = unsafe { std::slice::from_raw_parts_mut(partial.as_mut_ptr().cast::<u8>(), n) };
        assert_eq!(init, b"glommio");

        let mut oversized = [MaybeUninit::<u8>::uninit(); 32];
        let n = drain_rx_buf_into_uninit(&mut rx, &mut oversized[..8]);
        assert_eq!(n, 8);
        let init =
            unsafe { std::slice::from_raw_parts_mut(oversized.as_mut_ptr().cast::<u8>(), n) };
        assert_eq!(init, b"-uninit-");

        let mut delegated = [0xAAu8; 8];
        let uninit_delegated = unsafe {
            std::slice::from_raw_parts_mut(
                delegated.as_mut_ptr().cast::<MaybeUninit<u8>>(),
                delegated.len(),
            )
        };
        let n = drain_rx_buf_into_uninit(&mut rx, uninit_delegated);
        assert_eq!(n, 4);
        assert_eq!(&delegated[..4], b"miri");
        assert_eq!(&delegated[4..], &[0xAA; 4]);
        assert!(rx.is_empty());

        let src2 = b"spare-vec";
        rx.unfilled()[..src2.len()].copy_from_slice(src2);
        rx.handle_result(src2.len());
        let mut v = Vec::with_capacity(16);
        let spare = v.spare_capacity_mut();
        let spare_len = spare.len();
        let n = drain_rx_buf_into_uninit(&mut rx, spare);
        assert!(n <= spare_len);
        let new_len = v.len() + n;
        unsafe {
            v.set_len(new_len);
        }
        assert_eq!(&v, src2);

        #[cfg(feature = "bytes")]
        {
            use bytes::{BufMut, BytesMut};

            let src3 = b"bytes-mut";
            rx.unfilled()[..src3.len()].copy_from_slice(src3);
            rx.handle_result(src3.len());
            let mut bm = BytesMut::with_capacity(16);
            let dst = bm.chunk_mut();
            let chunk_len = dst.len();
            let slice = unsafe {
                std::slice::from_raw_parts_mut(
                    dst.as_mut_ptr().cast::<MaybeUninit<u8>>(),
                    chunk_len,
                )
            };
            let n = drain_rx_buf_into_uninit(&mut rx, slice);
            assert!(n <= chunk_len);
            unsafe {
                bm.advance_mut(n);
            }
            assert_eq!(&bm[..], src3);
        }
    }
}

#[cfg(test)]
mod miri_probes {
    use super::*;
    use crate::sys::{Arrival, ProvidedBuffers, RecvMultiState, Source, SourceType};
    use std::{cell::RefCell, rc::Rc, task::Waker};

    struct FakeFd;
    impl AsRawFd for FakeFd {
        fn as_raw_fd(&self) -> RawFd {
            -1
        }
    }

    type Pool = Rc<RefCell<ProvidedBuffers>>;

    fn pool(count: usize, size: usize) -> Pool {
        Rc::new(RefCell::new(ProvidedBuffers::unregistered(count, size)))
    }

    /// Simulates the kernel filling `len` bytes into the next ring buffers and
    /// the reactor queueing the arrival onto `multi`.
    fn arrive(multi: &Source, pool: &Pool, len: usize, seed: u8) {
        let bids = {
            let mut b = pool.borrow_mut();
            let (first, len) = b.kernel_fill(len, seed);
            b.lend_for_probe(first, len)
        };
        let mut st = multi.source_type_mut();
        let SourceType::RecvMulti(state) = &mut *st else {
            unreachable!()
        };
        state.ready.push_back(Arrival {
            bids,
            len,
            taken: 0,
            returned_bids: 0,
            contig_run_end: 0,
        });
        state.queued_bytes += len;
    }

    fn expected(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
    }

    fn multi_source(pool: &Pool) -> Source {
        Source::new(
            crate::IoRequirements::default(),
            -1,
            SourceType::RecvMulti(RecvMultiState::new(pool.clone(), true, usize::MAX)),
            None,
            None,
        )
    }

    fn stream(pool: &Pool, rx: usize) -> GlommioStream<FakeFd, Preallocated> {
        GlommioStream {
            rx_source: SourceDropGuard::new(Weak::new()),
            rx_multi: SourceDropGuard::with_source(Weak::new(), Some(multi_source(pool))),
            stream: NonBufferedStream {
                reactor: Weak::new(),
                stream: FakeFd,
                source_tx: SourceDropGuard::new(Weak::new()),
                source_rx: SourceDropGuard::new(Weak::new()),
                write_timeout: Timeout::new(Weak::new()),
                read_timeout: Timeout::new(Weak::new()),
                rx_consecutive: Cell::new(false),
                tx_consecutive: false,
                rx_poll_multi_refused: false,
                rx_seen_gen: Cell::new(0),
                rx_known_empty: Cell::new(false),
            },
            rx_buf: Preallocated::new(rx),
            rx_done: Cell::new(false),
            rx_multi_parked: false,
        }
    }

    /// Exercises `GlommioStream::drain_multi_into_uninit` across multi-buffer,
    /// short, and zero-byte arrivals while scribbling unlent buffers between
    /// reads to verify incremental recycling under Miri.
    #[test]
    fn drain_into_uninit_recycles_incrementally() {
        let p = pool(8, 16);
        let multi = multi_source(&p);
        arrive(&multi, &p, 40, 1);
        arrive(&multi, &p, 5, 100);
        arrive(&multi, &p, 0, 0);
        let mut got = Vec::new();
        for chunk in [10usize, 20, 100] {
            let mut out = vec![MaybeUninit::<u8>::uninit(); chunk];
            let (n, _) =
                GlommioStream::<FakeFd, Preallocated>::drain_multi_into_uninit(&multi, &mut out);
            got.extend_from_slice(unsafe {
                std::slice::from_raw_parts(out.as_ptr().cast::<u8>(), n)
            });
            p.borrow_mut().kernel_scribble_unlent();
        }
        let mut want = expected(40, 1);
        want.extend(expected(5, 100));
        assert_eq!(got, want);
        assert_eq!(p.borrow().held(), 0);
    }

    /// Exercises zero-copy `GlommioStream::poll_fill_buf` while concurrent
    /// kernel receives scribble unlent buffers in the same `ProvidedBuffers`
    /// allocation, verifying provenance and borrow validity across `consume`.
    #[test]
    fn poll_fill_buf_zero_copy_survives_kernel_activity() {
        let p = pool(8, 16);
        let mut s = stream(&p, 16);
        let multi = s.rx_multi.as_ref().unwrap();
        arrive(multi, &p, 40, 7);
        let cx = Context::from_waker(Waker::noop());
        let Poll::Ready(Ok(slice)) = s.poll_fill_buf(&cx) else {
            panic!()
        };
        assert_eq!(
            slice.as_ptr() as usize,
            p.borrow().address(0),
            "zero-copy path taken"
        );
        p.borrow_mut().kernel_scribble_unlent();
        assert_eq!(slice, &expected(40, 7)[..]);
        s.consume(20);
        p.borrow_mut().kernel_scribble_unlent();
        let Poll::Ready(Ok(slice)) = s.poll_fill_buf(&cx) else {
            panic!()
        };
        p.borrow_mut().kernel_scribble_unlent();
        assert_eq!(slice, &expected(40, 7)[20..]);
        s.consume(20);
        assert_eq!(p.borrow().held(), 0);
    }

    /// Rotates the buffer ring so a bundle wraps across non-adjacent buffer
    /// IDs `[7, 0, 1]` and verifies `poll_fill_buf` / `consume` splits at the
    /// discontinuity and preserves exact bytes under Miri.
    #[test]
    fn poll_fill_buf_non_adjacent_bids_and_wrap() {
        let p = pool(8, 16);
        let mut s = stream(&p, 16);
        let cx = Context::from_waker(Waker::noop());
        for _ in 0..7 {
            arrive(s.rx_multi.as_ref().unwrap(), &p, 16, 3);
            let mut out = [MaybeUninit::<u8>::uninit(); 16];
            assert!(matches!(
                s.poll_read_uninit(&cx, &mut out),
                Poll::Ready(Ok(16))
            ));
        }
        arrive(s.rx_multi.as_ref().unwrap(), &p, 40, 9);
        let mut seen = Vec::new();
        loop {
            let Poll::Ready(Ok(slice)) = s.poll_fill_buf(&cx) else {
                panic!()
            };
            if slice.is_empty() {
                break;
            }
            let n = slice.len().min(13);
            seen.extend_from_slice(&slice[..n]);
            p.borrow_mut().kernel_scribble_unlent();
            s.consume(n);
            p.borrow_mut().kernel_scribble_unlent();
            if seen.len() == 40 {
                break;
            }
        }
        assert_eq!(seen, expected(40, 9));
        assert_eq!(p.borrow().held(), 0);
    }

    /// Exercises `poll_read_vec` (both pre-reserved and 0-capacity growing),
    /// `poll_read` through the `&mut [u8]` -> `&mut [MaybeUninit<u8>]` cast,
    /// and small-read staging into `rx_buf` from multishot arrivals under Miri.
    #[test]
    fn read_vec_and_uninit_from_multishot() {
        let p = pool(8, 16);
        let mut s = stream(&p, 16);
        let cx = Context::from_waker(Waker::noop());
        arrive(s.rx_multi.as_ref().unwrap(), &p, 33, 50);
        let mut v: Vec<u8> = Vec::with_capacity(20);
        let Poll::Ready(Ok(n)) = s.poll_read_vec(&cx, &mut v) else {
            panic!()
        };
        assert_eq!(n, 20);
        p.borrow_mut().kernel_scribble_unlent();
        v.reserve(100);
        let Poll::Ready(Ok(n)) = s.poll_read_vec(&cx, &mut v) else {
            panic!()
        };
        assert_eq!(n, 13);
        assert_eq!(v, expected(33, 50));

        arrive(s.rx_multi.as_ref().unwrap(), &p, 10, 77);
        let mut grown: Vec<u8> = Vec::new();
        let Poll::Ready(Ok(n)) = s.poll_read_vec(&cx, &mut grown) else {
            panic!()
        };
        assert_eq!(n, 10);
        assert_eq!(grown, expected(10, 77));

        arrive(s.rx_multi.as_ref().unwrap(), &p, 3, 1);
        let mut init = [0u8; 8];
        assert!(matches!(s.poll_read(&cx, &mut init), Poll::Ready(Ok(3))));
        assert_eq!(&init[..3], &[1, 2, 3]);
        assert_eq!(p.borrow().held(), 0);
    }

    /// Drops a stream holding a partially consumed and partially returned
    /// bundled arrival and verifies every remaining lent buffer is returned
    /// exactly once without double-returning recycled front buffers.
    #[test]
    fn drop_with_partially_returned_arrival() {
        let p = pool(8, 16);
        let mut s = stream(&p, 16);
        let cx = Context::from_waker(Waker::noop());
        arrive(s.rx_multi.as_ref().unwrap(), &p, 48, 0);
        let mut out = [MaybeUninit::<u8>::uninit(); 20];
        assert!(matches!(
            s.poll_read_uninit(&cx, &mut out),
            Poll::Ready(Ok(20))
        ));
        assert_eq!(p.borrow().held(), 2);
        drop(s);
        assert_eq!(p.borrow().held(), 0);
        p.borrow_mut().kernel_scribble_unlent();
    }

    /// Exercises `Arrival::copy_to` and `poll_fill_buf` coalescing multiple
    /// small and zero-byte arrivals into `rx_buf` via `take_arrivals`.
    #[test]
    fn fill_buf_coalesces_small_arrivals_through_take_arrivals() {
        let p = pool(8, 16);
        let mut s = stream(&p, 64);
        let cx = Context::from_waker(Waker::noop());
        arrive(s.rx_multi.as_ref().unwrap(), &p, 5, 10);
        arrive(s.rx_multi.as_ref().unwrap(), &p, 7, 20);
        arrive(s.rx_multi.as_ref().unwrap(), &p, 0, 0);
        arrive(s.rx_multi.as_ref().unwrap(), &p, 20, 30);
        {
            let multi = s.rx_multi.as_ref().unwrap();
            let st = multi.source_type();
            let SourceType::RecvMulti(state) = &*st else {
                unreachable!()
            };
            let mut init = [0u8; 9];
            let n = state.ready[0].copy_to(&state.buffers.borrow(), 1, &mut init);
            assert_eq!(&init[..n], &expected(5, 10)[1..]);
        }
        let Poll::Ready(Ok(slice)) = s.poll_fill_buf(&cx) else {
            panic!()
        };
        let rx_start = slice.as_ptr() as usize;
        let pool_lo = p.borrow().address(0);
        assert!(
            rx_start < pool_lo || rx_start >= pool_lo + 8 * 16,
            "served from rx_buf"
        );
        let mut want = expected(5, 10);
        want.extend(expected(7, 20));
        want.extend(expected(20, 30));
        assert_eq!(slice, &want[..]);
        p.borrow_mut().kernel_scribble_unlent();
        let n = slice.len();
        s.consume(n);
        assert_eq!(p.borrow().held(), 0);
    }

    /// Exercises `poll_read_buf` into `bytes::BytesMut` (and `&mut dyn BufMut`)
    /// directly from multishot arrivals under Miri.
    #[cfg(feature = "bytes")]
    #[test]
    fn read_buf_bytesmut_from_multishot() {
        let p = pool(8, 16);
        let mut s = stream(&p, 16);
        let cx = Context::from_waker(Waker::noop());
        arrive(s.rx_multi.as_ref().unwrap(), &p, 30, 5);
        let mut bm = bytes::BytesMut::new();
        let dyn_bm: &mut dyn bytes::BufMut = &mut bm;
        let Poll::Ready(Ok(n)) = s.poll_read_buf(&cx, dyn_bm) else {
            panic!()
        };
        assert_eq!(n, 30);
        assert_eq!(&bm[..], &expected(30, 5)[..]);
        assert_eq!(p.borrow().held(), 0);
    }

    /// Confirms `ProvidedBuffers::contiguous_ptr` panics when `offset + len`
    /// overruns `bids.len() * size` into an adjacent unlent buffer, even when
    /// later buffers in the pool are lent and `end_byte` stays within the pool.
    #[test]
    #[should_panic]
    fn contiguous_ptr_panics_when_len_exceeds_run_bytes() {
        let mut p = ProvidedBuffers::unregistered(8, 16);
        let first_run = p.lend_for_probe(0, 32);
        let middle = p.lend_for_probe(2, 16);
        let second_run = p.lend_for_probe(3, 32);
        assert_eq!(first_run.as_slice(), &[0, 1]);
        assert_eq!(middle.as_slice(), &[2]);
        assert_eq!(second_run.as_slice(), &[3, 4]);
        p.give_back(2);
        let _ = p.contiguous_ptr(0, 0, 33, &first_run);
    }

    /// Confirms `ProvidedBuffers::bytes` panics in release and debug builds
    /// when asked to slice a buffer already returned to the ring.
    #[test]
    #[should_panic]
    fn provided_buffers_bytes_panics_on_unlent_bid() {
        let mut p = ProvidedBuffers::unregistered(4, 16);
        let bids = p.lend_for_probe(0, 16);
        p.give_back(bids[0]);
        let _ = p.bytes(bids[0], 1);
    }

    /// Confirms `Arrival::copy_to_uninit` panics in release and debug builds
    /// when asked to read from a buffer index behind `returned_bids`.
    #[test]
    #[should_panic(expected = "reading from a buffer already returned to the kernel")]
    fn copy_to_uninit_panics_on_returned_prefix() {
        let mut p = ProvidedBuffers::unregistered(4, 16);
        let bids = p.lend_for_probe(0, 32);
        let arrival = Arrival {
            bids,
            len: 32,
            taken: 16,
            returned_bids: 1,
            contig_run_end: 0,
        };
        let mut out = [MaybeUninit::<u8>::uninit(); 16];
        let _ = arrival.copy_to_uninit(&p, 0, &mut out);
    }
}
