//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! This module provides glommio's networking support.
use crate::{reactor::Reactor, sys};
use nix::sys::socket::{self, MsgFlags, SockFlag, SockaddrLike};
use std::{
    cell::Cell,
    io::{self, IoSlice},
    mem::MaybeUninit,
    os::{
        fd::AsRawFd,
        unix::io::{BorrowedFd, RawFd},
    },
};

/// Returns the canonical `InvalidInput` error used when address resolution
/// yields zero socket addresses for `bind` or `connect`.
pub(crate) fn empty_addr_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "could not resolve to any addresses",
    )
}

/// `None` when the call would block, so the caller falls back to the ring.
fn unless_would_block<T>(res: nix::Result<T>) -> Option<io::Result<T>> {
    match res {
        Err(nix::errno::Errno::EAGAIN) => None,
        res => Some(res.map_err(io::Error::from)),
    }
}

/// How many accepts in a row a listener completes without the ring before it
/// goes through the ring once.
///
/// Measured under a Unix connection flood beside a task sleeping 1ms in a
/// loop, median of 10 interleaved rounds: 16 keeps 60% of the unbounded
/// accept rate, 32 keeps 90% and 64 keeps 93%, while the sleeper's 90th
/// percentile wait grows from 1.1ms to 1.2ms to 1.4ms. Accepting only
/// through the ring keeps 43%. Past 32 the rate barely moves and the wait
/// keeps growing.
const IMMEDIATE_ACCEPT_BATCH: u32 = 32;

/// The accepts a listener has completed without the ring since it last went
/// through it.
///
/// An accept without the ring never yields. A listener that always has a
/// connection queued, or fails every accept with `EMFILE`, would be ready on
/// every poll, and an accept loop would starve the tasks that could drain it
/// or free a descriptor. So every [`IMMEDIATE_ACCEPT_BATCH`] accepts, and
/// whenever a preemption is due, the caller takes the ring's accept, which
/// waits for a reactor pass.
#[derive(Debug, Default)]
struct ImmediateAccepts(Cell<u32>);

impl ImmediateAccepts {
    /// Accepts a connection that is already waiting, without the ring. Closed
    /// on exec, as the ring's accept asks for too. `None` when the caller
    /// must take the ring's accept instead.
    fn accept(&self, reactor: &Reactor, fd: BorrowedFd<'_>) -> Option<io::Result<RawFd>> {
        let taken = self.0.get();
        if taken >= IMMEDIATE_ACCEPT_BATCH || reactor.need_preempt() {
            self.0.set(0);
            return None;
        }
        debug_assert!(
            {
                let flags = nix::fcntl::fcntl(fd, nix::fcntl::F_GETFL).unwrap();
                nix::fcntl::OFlag::from_bits_truncate(flags).contains(nix::fcntl::OFlag::O_NONBLOCK)
            },
            "listener is blocking; accept would park the executor"
        );
        let res = unless_would_block(socket::accept4(fd.as_raw_fd(), SockFlag::SOCK_CLOEXEC));
        self.0.set(if res.is_some() { taken + 1 } else { 0 });
        res
    }
}

/// The flags every send on a socket passes. `MSG_NOSIGNAL` turns a write to
/// a closed peer into `EPIPE`; without it the kernel also raises `SIGPIPE`,
/// which kills a process that leaves the signal at its default.
pub(crate) const SEND_FLAGS: MsgFlags = MsgFlags::MSG_NOSIGNAL;

/// Attempts a single non-blocking `send(2)` with [`SEND_FLAGS`] and
/// `MSG_DONTWAIT`, returning `None` when the socket buffer is full
/// (`EAGAIN` / `EWOULDBLOCK`).
///
/// Calls `libc::send` directly to avoid `nix::sys::socket::send`'s non-inlined
/// cross-crate wrapper on the hot TX path.
fn yolo_send(fd: RawFd, buf: &[u8]) -> Option<io::Result<usize>> {
    let flags = (SEND_FLAGS | MsgFlags::MSG_DONTWAIT).bits();
    let res = unsafe { libc::send(fd, buf.as_ptr().cast::<libc::c_void>(), buf.len(), flags) };
    if res >= 0 {
        Some(Ok(res as usize))
    } else {
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error();
        if raw == Some(libc::EAGAIN) || raw == Some(libc::EWOULDBLOCK) {
            None
        } else {
            Some(Err(err))
        }
    }
}

fn yolo_peek(fd: RawFd, buf: &mut [u8]) -> Option<io::Result<usize>> {
    unless_would_block(socket::recv(
        fd,
        buf,
        MsgFlags::MSG_DONTWAIT | MsgFlags::MSG_PEEK,
    ))
}

fn yolo_recv(fd: RawFd, buf: &mut [u8]) -> Option<io::Result<usize>> {
    unless_would_block(socket::recv(fd, buf, MsgFlags::MSG_DONTWAIT))
}

/// Attempts a single non-blocking `recv(2)` with `MSG_TRUNC`, returning
/// `(copied_len, truncated)` where `copied_len == real_len.min(buf.len())` and
/// `truncated == (real_len > buf.len())`, or `None` when the socket has nothing
/// ready (`EAGAIN` / `EWOULDBLOCK`).
fn yolo_recv_with_trunc(fd: RawFd, buf: &mut [u8]) -> Option<io::Result<(usize, bool)>> {
    let flags = (MsgFlags::MSG_DONTWAIT | MsgFlags::MSG_TRUNC).bits();
    let ret = unsafe {
        libc::recv(
            fd,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len(),
            flags,
        )
    };
    if ret < 0 {
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EAGAIN) => None,
            #[allow(unreachable_patterns)]
            Some(libc::EWOULDBLOCK) => None,
            _ => Some(Err(err)),
        }
    } else {
        let real_len = ret as usize;
        let copied = real_len.min(buf.len());
        Some(Ok((copied, real_len > buf.len())))
    }
}

/// One non-blocking `recv` into an uninitialized slice; `None` when the socket
/// has nothing ready (`EAGAIN`/`EWOULDBLOCK`).
///
/// Calls `libc::recv` directly without `MSG_TRUNC`, so a non-negative return
/// `n` always satisfies `n <= buf.len()` and guarantees `buf[..n]` is
/// initialized while leaving `buf[n..]` untouched (never writing uninitialized
/// bytes into `buf`).
fn yolo_recv_uninit(fd: RawFd, buf: &mut [MaybeUninit<u8>]) -> Option<io::Result<usize>> {
    let ret = unsafe {
        libc::recv(
            fd,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len(),
            MsgFlags::MSG_DONTWAIT.bits(),
        )
    };
    if ret < 0 {
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EAGAIN) => None,
            #[allow(unreachable_patterns)]
            Some(libc::EWOULDBLOCK) => None,
            _ => Some(Err(err)),
        }
    } else {
        let n = ret as usize;
        assert!(
            n <= buf.len(),
            "libc::recv returned {n} bytes for a {}-byte buffer",
            buf.len()
        );
        Some(Ok(n))
    }
}

fn yolo_recvmsg<T: SockaddrLike>(
    fd: RawFd,
    buf: &mut [u8],
    flags: MsgFlags,
) -> Option<io::Result<(usize, T)>> {
    match sys::recvmsg_syscall(
        fd,
        buf.as_mut_ptr(),
        buf.len(),
        (flags | MsgFlags::MSG_DONTWAIT).bits(),
    ) {
        Ok(x) => Some(Ok(x)),
        Err(err) => match err.kind() {
            io::ErrorKind::WouldBlock => None,
            _ => Some(Err(err)),
        },
    }
}

/// The vectored counterpart of [`yolo_send`].
///
/// Leading and trailing empty slices are skipped; if no non-empty slice
/// remains, this delegates to `yolo_send(fd, &[])` so pending socket errors
/// (such as `BrokenPipe` after `Shutdown::Write`) are reported consistently
/// with scalar zero-length writes. When only a single non-empty slice remains
/// (including after a partial vectored write drains a frame header), this
/// dispatches directly to [`yolo_send`] to avoid kernel `msghdr` and `iovec`
/// copying. Anything beyond `UIO_MAXIOV` slices is truncated, which the caller
/// already handles: a prefix write is a short write.
fn yolo_sendv(fd: RawFd, bufs: &[IoSlice<'_>]) -> Option<io::Result<usize>> {
    let Some(first) = bufs.iter().position(|b| !b.is_empty()) else {
        return yolo_send(fd, &[]);
    };
    let bufs = &bufs[first..];
    let bufs = &bufs[..std::cmp::min(bufs.len(), libc::UIO_MAXIOV as usize)];
    let last = bufs
        .iter()
        .rposition(|b| !b.is_empty())
        .expect("bufs[0] is non-empty");
    let bufs = &bufs[..=last];
    if bufs.len() == 1 {
        return yolo_send(fd, &bufs[0]);
    }
    unless_would_block(socket::sendmsg::<()>(
        fd,
        bufs,
        &[],
        SEND_FLAGS | MsgFlags::MSG_DONTWAIT,
        None,
    ))
}

fn yolo_sendmsg(fd: RawFd, buf: &[u8], addr: &impl SockaddrLike) -> Option<io::Result<usize>> {
    unless_would_block(socket::sendmsg(
        fd,
        &[IoSlice::new(buf)],
        &[],
        SEND_FLAGS | MsgFlags::MSG_DONTWAIT,
        Some(addr),
    ))
}

#[cfg(test)]
mod completion_read_tests;
mod datagram;
pub(crate) mod dns;
#[cfg(test)]
mod multishot_tests;
mod stream;
mod tcp_socket;
mod udp_socket;
mod unix;
pub use self::{
    dns::{lookup_host, DnsConfig, DnsError, ToSocketAddrs},
    stream::{Buffered, NonBuffered, OwnedRxBuf, Preallocated, RxBuf},
    tcp_socket::{
        AcceptedTcpStream, TcpConnector, TcpKeepalive, TcpListener, TcpListenerBuilder,
        TcpReadHalf, TcpStream, TcpWriteHalf,
    },
    udp_socket::UdpSocket,
    unix::{
        AcceptedUnixStream, UnixDatagram, UnixListener, UnixReadHalf, UnixStream, UnixWriteHalf,
    },
};

#[cfg(test)]
mod test {
    use super::{TcpListener, UnixListener, UnixStream, IMMEDIATE_ACCEPT_BATCH};
    use crate::{
        test_utils::make_tmp_test_directory, timer::Timer, GlommioError, LocalExecutor,
        LocalExecutorBuilder, Placement,
    };
    use futures_lite::io::{AsyncWrite, AsyncWriteExt};
    use rusty_fork::rusty_fork_test;
    use std::{
        cell::Cell,
        future::Future,
        io::{self, IoSlice},
        rc::Rc,
        time::{Duration, Instant},
    };

    /// Puts `SIGPIPE` back to the default that kills the process, as a host
    /// that is not a Rust binary can leave it.
    fn restore_default_sigpipe() {
        assert_ne!(
            unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) },
            libc::SIG_ERR
        );
    }

    /// Writes to a stream whose peer is gone until the write reports the
    /// broken pipe. A reset may come first, and a write may still be
    /// accepted before the peer's close arrives.
    async fn write_until_broken(stream: &mut (impl AsyncWrite + Unpin), vectored: bool) {
        for _ in 0..100 {
            let res = if vectored {
                stream
                    .write_vectored(&[IoSlice::new(b"x"), IoSlice::new(b"y")])
                    .await
            } else {
                stream.write(b"x").await
            };
            match res {
                Ok(_) => {
                    Timer::new(Duration::from_millis(1)).await;
                }
                Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
                Err(err) => {
                    assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
                    return;
                }
            }
        }
        panic!("the closed peer was never reported");
    }

    async fn tcp_stream_with_a_closed_peer() -> super::TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let stream = listener.accept().await.unwrap();
        drop(peer);
        stream
    }

    /// An executor whose preempt timer never fires, so that only the bound
    /// on immediate accepts can make an accept loop yield.
    fn never_preempted() -> LocalExecutor {
        LocalExecutorBuilder::new(Placement::Unbound)
            .preempt_timer(Duration::MAX)
            .make()
            .unwrap()
    }

    fn set_descriptor_limit(limit: &libc::rlimit) {
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, limit) }, 0);
    }

    /// Lowers the descriptor limit to the lowest free descriptor, so that
    /// accepting a connection already queued fails with `EMFILE`, and has
    /// another task put the limit back 20ms later. `accept` is retried on
    /// every error, as an accept loop does, so it can only succeed once it
    /// has let that task run.
    async fn accept_once_a_descriptor_is_freed<T, F>(accept: impl Fn() -> F)
    where
        F: Future<Output = crate::Result<T>>,
    {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        let lowest_free = std::fs::File::open("/dev/null").unwrap();
        set_descriptor_limit(&libc::rlimit {
            rlim_cur: std::os::fd::AsRawFd::as_raw_fd(&lowest_free) as libc::rlim_t,
            ..limit
        });
        drop(lowest_free);

        let freed = Rc::new(Cell::new(false));
        let freer = crate::spawn_local({
            let freed = freed.clone();
            async move {
                Timer::new(Duration::from_millis(20)).await;
                set_descriptor_limit(&limit);
                freed.set(true);
            }
        })
        .detach();

        let start = Instant::now();
        let mut failures = 0u64;
        while start.elapsed() < Duration::from_secs(5) {
            match accept().await {
                Ok(_) => break,
                Err(GlommioError::IoError(err)) if err.raw_os_error() == Some(libc::EMFILE) => {
                    failures += 1;
                }
                Err(err) => panic!("{err}"),
            }
        }
        let elapsed = start.elapsed();
        set_descriptor_limit(&limit);
        drop(freer);
        assert!(failures > 0, "the accept never ran into the limit");
        assert!(
            freed.get(),
            "the accept loop failed {failures} times in {elapsed:?} and never let the other task run"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "the other task waited {elapsed:?} for a 20ms timer, over {failures} failures"
        );
    }

    /// Once a preemption is due, an accept goes through the ring although a
    /// connection is queued and the batch of immediate accepts is not used
    /// up.
    #[test]
    fn a_tcp_accept_with_a_preemption_due_goes_through_the_ring() {
        let ex = LocalExecutorBuilder::new(Placement::Unbound)
            .preempt_timer(Duration::from_millis(2))
            .make()
            .unwrap();
        ex.run(async {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            Timer::new(Duration::from_millis(1)).await;
            let start = Instant::now();
            while !crate::executor().need_preempt() {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "no preemption in 5s with a 2ms preempt timer"
                );
            }
            assert!(
                futures_lite::future::poll_once(listener.accept())
                    .await
                    .is_none(),
                "the accept did not wait for the ring with a preemption due"
            );
            listener.accept().await.unwrap();
        });
    }

    /// An accept loop on a listener that never runs dry still lets other
    /// tasks run, within one batch of immediate accepts. The loop queues each
    /// connection itself before accepting it, so every accept finds one
    /// waiting. The other task yields once first: a spawned task is polled at
    /// once, and would otherwise be done before the loop starts.
    #[test]
    fn a_unix_accept_loop_that_never_runs_dry_lets_other_tasks_run() {
        never_preempted().run(async {
            let td = make_tmp_test_directory("uds-accept-flood");
            let path = td.path.join("listener");
            let listener = UnixListener::bind(&path).unwrap();
            let ran = Rc::new(Cell::new(false));
            let other = crate::spawn_local({
                let ran = ran.clone();
                async move {
                    futures_lite::future::yield_now().await;
                    ran.set(true);
                }
            })
            .detach();
            let start = Instant::now();
            let mut accepted = 0u64;
            while !ran.get() && start.elapsed() < Duration::from_secs(5) {
                let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
                drop(listener.accept().await.unwrap());
                accepted += 1;
            }
            drop(other);
            assert!(accepted > 0, "the other task ran before the loop");
            assert!(
                ran.get(),
                "{accepted} accepts in {:?} and the other task never ran",
                start.elapsed()
            );
            assert!(
                accepted <= u64::from(IMMEDIATE_ACCEPT_BATCH) + 1,
                "the other task waited for {accepted} accepts"
            );
        });
    }

    fn assert_a_connection_is_queued(listener: &UnixListener) {
        let mut pfd = libc::pollfd {
            fd: std::os::fd::AsRawFd::as_raw_fd(listener),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut pfd, 1, 0) },
            1,
            "no connection is queued"
        );
    }

    /// A listener that always has a connection queued goes through the ring
    /// once after every full batch of immediate accepts, and then starts a
    /// new batch rather than staying on the ring.
    #[test]
    fn a_unix_listener_takes_the_ring_once_per_batch() {
        never_preempted().run(async {
            let td = make_tmp_test_directory("uds-accept-batches");
            let path = td.path.join("listener");
            let listener = UnixListener::bind(&path).unwrap();
            let mut through_the_ring = Vec::new();
            for i in 0..200 {
                let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
                assert_a_connection_is_queued(&listener);
                let accept = listener.accept();
                futures_lite::pin!(accept);
                match futures_lite::future::poll_once(&mut accept).await {
                    Some(stream) => drop(stream.unwrap()),
                    None => {
                        through_the_ring.push(i);
                        accept.await.unwrap();
                    }
                }
            }
            let batch = IMMEDIATE_ACCEPT_BATCH as usize;
            let expected: Vec<_> = (batch..200).step_by(batch + 1).collect();
            assert_eq!(through_the_ring, expected);
        });
    }

    /// An accept that finds nothing queued goes through the ring and starts
    /// a new batch, so a full batch of immediate accepts follows it.
    #[test]
    fn a_unix_accept_that_would_block_starts_a_new_batch() {
        never_preempted().run(async {
            let td = make_tmp_test_directory("uds-accept-would-block");
            let path = td.path.join("listener");
            let listener = UnixListener::bind(&path).unwrap();
            let accept_immediately = |i: u32| {
                let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
                assert_a_connection_is_queued(&listener);
                let accept = futures_lite::future::poll_once(listener.accept());
                async move {
                    assert!(
                        accept.await.is_some(),
                        "accept {i} of the batch went through the ring"
                    );
                }
            };
            for i in 0..IMMEDIATE_ACCEPT_BATCH - 1 {
                accept_immediately(i).await;
            }

            let accept = listener.accept();
            futures_lite::pin!(accept);
            assert!(
                futures_lite::future::poll_once(&mut accept).await.is_none(),
                "an accept with nothing queued completed"
            );
            let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
            accept.await.unwrap();

            for i in 0..IMMEDIATE_ACCEPT_BATCH {
                accept_immediately(i).await;
            }
        });
    }

    /// Spawns a 1 ms sleeper task that flips `stop` when it wakes and returns
    /// how long it waited. Call right before entering a tight loop so socket
    /// setup time is not counted against the sleeper.
    fn spawn_1ms_sleeper() -> (Rc<Cell<bool>>, crate::Task<Duration>) {
        let stop = Rc::new(Cell::new(false));
        let stop_sleeper = stop.clone();
        let start = Instant::now();
        let sleeper = crate::spawn_local(async move {
            Timer::new(Duration::from_millis(1)).await;
            stop_sleeper.set(true);
            start.elapsed()
        });
        (stop, sleeper)
    }

    /// Runs `body` on a 5 ms preempting executor and verifies the sleeper woke
    /// promptly after at least one loop iteration.
    fn assert_yolo_loop_does_not_starve_sleeper<F, Fut>(label: &str, body: F)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = (usize, Duration)>,
    {
        LocalExecutorBuilder::new(Placement::Unbound)
            .preempt_timer(Duration::from_millis(5))
            .make()
            .unwrap()
            .run(async move {
                let (ops, waited) = body().await;
                assert!(ops > 0, "{label}: loop never executed");
                assert!(
                    waited < Duration::from_secs(1),
                    "{label}: 1 ms sleeper starved for {waited:?} ({ops} ops)"
                );
            });
    }

    /// Regression test for #237: a tight TCP `write` loop against a draining
    /// peer and a tight `BrokenPipe` retry loop (both scalar and vectored)
    /// yield once preemption is due instead of starving other tasks.
    #[test]
    fn tcp_yolo_write_and_broken_pipe_loops_yield_on_preemption() {
        use super::TcpStream;
        use std::{
            io::Read as _,
            sync::{
                atomic::{AtomicBool, Ordering},
                Arc,
            },
        };

        assert_yolo_loop_does_not_starve_sleeper("tcp write flood", || async move {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let done = Arc::new(AtomicBool::new(false));
            let done_bg = done.clone();
            let drainer = std::thread::spawn(move || {
                let (mut peer, _) = listener.accept().unwrap();
                peer.set_read_timeout(Some(Duration::from_millis(50)))
                    .unwrap();
                let mut sink = [0u8; 4096];
                while !done_bg.load(Ordering::Relaxed) {
                    match peer.read(&mut sink) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(err)
                            if matches!(
                                err.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                    }
                }
            });

            let mut stream = TcpStream::connect(addr).await.unwrap();
            let (stop, sleeper) = spawn_1ms_sleeper();
            let payload = [0x42u8; 64];
            let mut ops = 0usize;
            while !stop.get() {
                let _ = stream.write(&payload).await;
                ops += 1;
            }
            let waited = sleeper.await;
            done.store(true, Ordering::Relaxed);
            drop(stream);
            drainer.join().unwrap();
            (ops, waited)
        });

        assert_yolo_loop_does_not_starve_sleeper("tcp broken pipe write", || async move {
            let mut stream = tcp_stream_with_a_closed_peer().await;
            let (stop, sleeper) = spawn_1ms_sleeper();
            let mut ops = 0usize;
            while !stop.get() {
                let _ = stream.write(b"x").await;
                ops += 1;
            }
            (ops, sleeper.await)
        });

        assert_yolo_loop_does_not_starve_sleeper("tcp broken pipe vectored write", || async move {
            let mut stream = tcp_stream_with_a_closed_peer().await;
            let (stop, sleeper) = spawn_1ms_sleeper();
            let mut ops = 0usize;
            while !stop.get() {
                let slices = [IoSlice::new(b"a"), IoSlice::new(b"b")];
                let _ = stream.write_vectored(&slices).await;
                ops += 1;
            }
            (ops, sleeper.await)
        });
    }

    /// Regression test for #237: tight TCP `read` (both unbuffered and
    /// buffered) and `peek` loops yield once preemption is due instead of
    /// starving a sleeper task.
    #[test]
    fn tcp_yolo_read_and_peek_loops_yield_on_preemption() {
        use super::TcpStream;
        use futures_lite::io::AsyncReadExt;
        use std::{
            io::Write as _,
            sync::{
                atomic::{AtomicBool, Ordering},
                Arc,
            },
        };

        for buffered in [false, true] {
            let label = if buffered {
                "tcp buffered read flood"
            } else {
                "tcp unbuffered read flood"
            };
            assert_yolo_loop_does_not_starve_sleeper(label, || async move {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let done = Arc::new(AtomicBool::new(false));
                let done_bg = done.clone();
                let flooder = std::thread::spawn(move || {
                    let (mut peer, _) = listener.accept().unwrap();
                    peer.set_write_timeout(Some(Duration::from_millis(50)))
                        .unwrap();
                    let chunk = [0x55u8; 4096];
                    while !done_bg.load(Ordering::Relaxed) {
                        match peer.write(&chunk) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                ) => {}
                            Err(_) => break,
                        }
                    }
                });

                let stream = TcpStream::connect(addr).await.unwrap();
                let mut buf = [0u8; 16];
                let mut ops = 0usize;
                let waited = if buffered {
                    let mut stream = stream.buffered();
                    let (stop, sleeper) = spawn_1ms_sleeper();
                    while !stop.get() {
                        let _ = stream.read(&mut buf).await;
                        ops += 1;
                    }
                    let waited = sleeper.await;
                    done.store(true, Ordering::Relaxed);
                    drop(stream);
                    waited
                } else {
                    let mut stream = stream;
                    let (stop, sleeper) = spawn_1ms_sleeper();
                    while !stop.get() {
                        let _ = stream.read(&mut buf).await;
                        ops += 1;
                    }
                    let waited = sleeper.await;
                    done.store(true, Ordering::Relaxed);
                    drop(stream);
                    waited
                };
                flooder.join().unwrap();
                (ops, waited)
            });
        }

        assert_yolo_loop_does_not_starve_sleeper("tcp peek loop", || async move {
            let (mut tx, rx) = UnixStream::pair().unwrap();
            tx.write_all(b"hello").await.unwrap();
            let (stop, sleeper) = spawn_1ms_sleeper();
            let mut buf = [0u8; 5];
            let mut ops = 0usize;
            while !stop.get() {
                let n = rx.peek(&mut buf).await.unwrap();
                assert_eq!(n, 5);
                ops += 1;
            }
            (ops, sleeper.await)
        });
    }

    /// Regression test for #237: tight UDP `send_to`, `peek`, and `peek_from`
    /// loops yield on preemption without starving a sleeper and without
    /// disabling `rx_yolo` / `tx_yolo`.
    #[test]
    fn udp_yolo_send_and_peek_loops_yield_without_disabling_yolo() {
        use super::UdpSocket;

        assert_yolo_loop_does_not_starve_sleeper("udp send_to loop", || async move {
            let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let rx_addr = rx.local_addr().unwrap();
            let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let (stop, sleeper) = spawn_1ms_sleeper();
            let mut ops = 0usize;
            while !stop.get() {
                let _ = tx.send_to(b"ping", rx_addr).await;
                ops += 1;
            }
            assert!(tx.tx_yolo(), "preemption yield must not disable tx_yolo");
            (ops, sleeper.await)
        });

        assert_yolo_loop_does_not_starve_sleeper("udp peek_from loop", || async move {
            let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let rx_addr = rx.local_addr().unwrap();
            let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
            tx.send_to(b"hello", rx_addr).await.unwrap();
            let (stop, sleeper) = spawn_1ms_sleeper();
            let mut buf = [0u8; 8];
            let mut ops = 0usize;
            while !stop.get() {
                let (n, _) = rx.peek_from(&mut buf).await.unwrap();
                assert_eq!(n, 5);
                ops += 1;
            }
            assert!(rx.rx_yolo(), "preemption yield must not disable rx_yolo");
            (ops, sleeper.await)
        });

        assert_yolo_loop_does_not_starve_sleeper("udp connected peek loop", || async move {
            let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
            rx.connect(tx.local_addr().unwrap()).await.unwrap();
            tx.connect(rx.local_addr().unwrap()).await.unwrap();
            tx.send(b"hello").await.unwrap();
            let (stop, sleeper) = spawn_1ms_sleeper();
            let mut buf = [0u8; 8];
            let mut ops = 0usize;
            while !stop.get() {
                let n = rx.peek(&mut buf).await.unwrap();
                assert_eq!(n, 5);
                ops += 1;
            }
            assert!(rx.rx_yolo(), "preemption yield must not disable rx_yolo");
            (ops, sleeper.await)
        });
    }

    /// Guards against livelock when `preempt_timer` is `Duration::ZERO` (every
    /// round starts with `need_preempt() == true`) and verifies cancel safety
    /// when a datagram `recv` is dropped while yielding on preemption.
    #[test]
    fn yolo_paths_make_forward_progress_under_zero_preempt_timer_and_stay_cancel_safe() {
        use super::{TcpListener, TcpStream, UdpSocket};
        use futures_lite::io::AsyncReadExt;

        LocalExecutorBuilder::new(Placement::Unbound)
            .preempt_timer(Duration::ZERO)
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let accept = crate::spawn_local(async move { listener.accept().await.unwrap() });
                let mut client = TcpStream::connect(addr).await.unwrap();
                let mut server = accept.await;

                for _ in 0..8 {
                    client.write_all(b"abcd").await.unwrap();
                    let mut peeked = [0u8; 4];
                    assert_eq!(server.peek(&mut peeked).await.unwrap(), 4);
                    assert_eq!(&peeked, b"abcd");
                    let mut got = [0u8; 4];
                    server.read_exact(&mut got).await.unwrap();
                    assert_eq!(&got, b"abcd");
                }

                let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
                let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
                let rx_addr = rx.local_addr().unwrap();
                for _ in 0..8 {
                    assert_eq!(tx.send_to(b"xyz", rx_addr).await.unwrap(), 3);
                    let mut buf = [0u8; 8];
                    let (n, _) = rx.peek_from(&mut buf).await.unwrap();
                    assert_eq!((n, &buf[..n]), (3, &b"xyz"[..]));
                    let (n, _) = rx.recv_from(&mut buf).await.unwrap();
                    assert_eq!((n, &buf[..n]), (3, &b"xyz"[..]));
                }
            });

        LocalExecutorBuilder::new(Placement::Unbound)
            .preempt_timer(Duration::from_millis(2))
            .make()
            .unwrap()
            .run(async {
                let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
                let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
                rx.connect(tx.local_addr().unwrap()).await.unwrap();
                tx.connect(rx.local_addr().unwrap()).await.unwrap();
                tx.send(b"warmup").await.unwrap();
                let mut scratch = [0u8; 8];
                assert_eq!(rx.recv(&mut scratch).await.unwrap(), 6);
                tx.send(b"keepme").await.unwrap();

                while !crate::executor().need_preempt() {}
                assert!(
                    futures_lite::future::poll_once(rx.recv(&mut scratch))
                        .await
                        .is_none(),
                    "preempted recv must yield before consuming datagram"
                );
                let mut got = [0u8; 8];
                let n = rx.recv(&mut got).await.unwrap();
                assert_eq!(&got[..n], b"keepme");
            });
    }

    /// Repeated `peek` calls on a stream with a completed `rx_source` (left
    /// behind by a cancelled buffered read) or a terminal multishot receive
    /// must yield on preemption instead of starving peer tasks.
    #[test]
    fn completed_rx_source_and_terminal_multishot_peek_loops_yield_on_preemption() {
        use super::{Preallocated, TcpListener, TcpStream};
        use futures_lite::io::AsyncReadExt;

        assert_yolo_loop_does_not_starve_sleeper("completed rx_source peek loop", || async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let accept = crate::spawn_local(async move { listener.accept().await.unwrap() });
            let mut client = TcpStream::connect(addr).await.unwrap();
            let mut server = accept.await.buffered_with(Preallocated::new(128));
            assert!(!server.multishot_armed());
            let mut small = [0u8; 4];
            assert!(
                futures_lite::future::poll_once(server.read(&mut small))
                    .await
                    .is_none(),
                "empty buffered tcp read must arm rx_source"
            );
            assert!(
                server.rx_source_pending(),
                "cancelled buffered read must leave rx_source armed"
            );
            client.write_all(b"hello").await.unwrap();
            crate::timer::sleep(Duration::from_millis(5)).await;
            let (stop, sleeper) = spawn_1ms_sleeper();
            let mut buf = [0u8; 8];
            let mut ops = 0usize;
            while !stop.get() {
                let n = server.peek(&mut buf).await.unwrap();
                assert_eq!((n, &buf[..n]), (5, &b"hello"[..]));
                ops += 1;
            }
            assert!(server.rx_source_pending());
            (ops, sleeper.await)
        });

        assert_yolo_loop_does_not_starve_sleeper("terminal multishot peek loop", || async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let accept = crate::spawn_local(async move { listener.accept().await.unwrap() });
            let client = TcpStream::connect(addr).await.unwrap();
            let mut server = accept.await.buffered();
            let mut scratch = [0u8; 8];
            assert!(
                futures_lite::future::poll_once(server.read(&mut scratch))
                    .await
                    .is_none(),
                "empty buffered tcp read must arm receive"
            );
            drop(client);
            crate::timer::sleep(Duration::from_millis(5)).await;
            let (stop, sleeper) = spawn_1ms_sleeper();
            let mut buf = [0u8; 8];
            let mut ops = 0usize;
            while !stop.get() {
                let n = server.peek(&mut buf).await.unwrap();
                assert_eq!(n, 0);
                ops += 1;
            }
            (ops, sleeper.await)
        });
    }

    /// A timer waker invoked by the reactor between slices (while no task
    /// queue is active and `need_preempt()` is still set) may poll a future
    /// that performs repeated immediate socket reads or calls
    /// `yield_if_needed()` without panicking.
    #[test]
    fn preempted_timer_waker_without_active_queue_does_not_panic() {
        use super::UnixStream;
        use crate::timer::Timer;
        use futures_lite::io::AsyncReadExt;
        use std::{
            cell::RefCell,
            future::Future,
            pin::{pin, Pin},
            sync::{
                atomic::{AtomicBool, Ordering},
                Arc,
            },
            task::{Context, Poll, Wake, Waker},
            time::Instant,
        };

        thread_local! {
            static INLINE_STREAM: RefCell<Option<UnixStream>> = const { RefCell::new(None) };
        }

        struct InlinePollingWaker {
            saw_preempt_without_queue: Arc<AtomicBool>,
        }

        impl Wake for InlinePollingWaker {
            fn wake(self: Arc<Self>) {
                if !crate::executor().need_preempt() {
                    return;
                }
                assert!(
                    !crate::executor::try_mark_yield_if_needed(),
                    "must not mark yield when no task queue is active"
                );
                let mut cx = Context::from_waker(Waker::noop());
                assert!(pin!(crate::executor().yield_if_needed())
                    .poll(&mut cx)
                    .is_ready());
                INLINE_STREAM.with(|slot| {
                    let mut borrow = slot.borrow_mut();
                    let rx = borrow.as_mut().expect("inline stream missing");
                    let mut b1 = [0u8; 1];
                    let mut b2 = [0u8; 1];
                    assert!(matches!(
                        pin!(rx.read(&mut b1)).poll(&mut cx),
                        Poll::Ready(Ok(1))
                    ));
                    assert!(matches!(
                        pin!(rx.read(&mut b2)).poll(&mut cx),
                        Poll::Ready(Ok(1))
                    ));
                    assert_eq!((b1[0], b2[0]), (b'a', b'b'));
                });
                self.saw_preempt_without_queue
                    .store(true, Ordering::Relaxed);
            }
        }

        let _cleanup = scopeguard::guard((), |()| {
            INLINE_STREAM.with(|slot| {
                let _ = slot.borrow_mut().take();
            });
        });

        LocalExecutorBuilder::new(Placement::Unbound)
            .preempt_timer(Duration::from_millis(1))
            .make()
            .unwrap()
            .run(async {
                let (mut tx, rx) = UnixStream::pair().unwrap();
                tx.write_all(b"ab").await.unwrap();
                INLINE_STREAM.with(|slot| {
                    *slot.borrow_mut() = Some(rx);
                });

                let saw = Arc::new(AtomicBool::new(false));
                let waker = Waker::from(Arc::new(InlinePollingWaker {
                    saw_preempt_without_queue: saw.clone(),
                }));
                let mut timer = pin!(Timer::new(Duration::from_millis(1)));
                let mut cx = Context::from_waker(&waker);
                assert!(Pin::new(&mut timer).poll(&mut cx).is_pending());

                let start = Instant::now();
                while !crate::executor().need_preempt()
                    || start.elapsed() < Duration::from_millis(3)
                {}
                crate::executor().yield_now().await;
                assert!(
                    saw.load(Ordering::Relaxed),
                    "timer waker must run between slices with preemption pending"
                );
            });
    }

    rusty_fork_test! {
        /// An accept loop that keeps failing with `EMFILE` still lets the
        /// task that would free a descriptor run, although each accept fails
        /// at once without the ring.
        #[test]
        fn a_tcp_accept_loop_out_of_descriptors_lets_other_tasks_run() {
            never_preempted().run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                accept_once_a_descriptor_is_freed(|| listener.accept()).await;
            });
        }

        /// The Unix listener accepts without the ring as well.
        #[test]
        fn a_unix_accept_loop_out_of_descriptors_lets_other_tasks_run() {
            never_preempted().run(async {
                let td = make_tmp_test_directory("uds-accept-emfile");
                let path = td.path.join("listener");
                let listener = UnixListener::bind(&path).unwrap();
                let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
                accept_once_a_descriptor_is_freed(|| listener.accept()).await;
            });
        }

        /// A write to a TCP peer that has gone returns `EPIPE` and leaves
        /// the process alive. Forked, since the signal disposition is per
        /// process.
        #[test]
        fn a_write_to_a_closed_tcp_peer_is_an_error_not_a_signal() {
            restore_default_sigpipe();
            test_executor!(async move {
                let mut stream = tcp_stream_with_a_closed_peer().await;
                write_until_broken(&mut stream, false).await;
            });
        }

        /// The vectored write takes its own syscall, and must not raise
        /// `SIGPIPE` either.
        #[test]
        fn a_vectored_write_to_a_closed_tcp_peer_is_an_error_not_a_signal() {
            restore_default_sigpipe();
            test_executor!(async move {
                let mut stream = tcp_stream_with_a_closed_peer().await;
                write_until_broken(&mut stream, true).await;
            });
        }

        /// A Unix stream reports a closed peer on the first write, with
        /// `SIGPIPE` unless the send says otherwise.
        #[test]
        fn a_write_to_a_closed_unix_peer_is_an_error_not_a_signal() {
            restore_default_sigpipe();
            test_executor!(async move {
                let (mut stream, peer) = UnixStream::pair().unwrap();
                drop(peer);
                write_until_broken(&mut stream, false).await;
            });
        }
    }
}
