//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use super::{
    dns::{self, ConnectTarget, HostnameConnectPlan, SingleOrMany},
    empty_addr_error,
    stream::GlommioStream,
    ToSocketAddrs as AsyncToSocketAddrs,
};
use crate::{
    net::{
        stream::{Buffered, NonBuffered, Preallocated, RxBuf},
        ImmediateAccepts,
    },
    reactor::Reactor,
    sys::Source,
    timer::Timer,
    GlommioError,
};
use futures_lite::{
    future::poll_fn,
    io::{AsyncBufRead, AsyncRead, AsyncWrite},
    ready,
    stream::{self, Stream},
};
use nix::sys::socket::SockaddrStorage;
use pin_project_lite::pin_project;
use smallvec::SmallVec;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    cell::RefCell,
    collections::VecDeque,
    future::Future,
    io::{self, IoSlice},
    mem::MaybeUninit,
    net::{self, Shutdown, SocketAddr, ToSocketAddrs as StdToSocketAddrs},
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::io::{AsRawFd, FromRawFd, IntoRawFd, RawFd},
    },
    pin::Pin,
    rc::{Rc, Weak},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use crate::Result;

/// Parameters for TCP keepalive probes (`SO_KEEPALIVE`, `TCP_KEEPIDLE`,
/// `TCP_KEEPINTVL`, and `TCP_KEEPCNT`).
///
/// Pass `Some(keepalive)` to [`TcpStream::set_keepalive`],
/// [`TcpWriteHalf::set_keepalive`], [`TcpListener::set_keepalive`], or
/// [`TcpListenerBuilder::keepalive`] to enable keepalive probes, or `None` to
/// disable `SO_KEEPALIVE`.
///
/// Any parameter left unset (`None`) preserves the socket's existing kernel
/// setting (the OS default on a fresh socket). Linux enforces whole-second
/// granularity for `TCP_KEEPIDLE` and `TCP_KEEPINTVL`, truncating sub-second
/// parts and rejecting values below 1 second or above the kernel's configured
/// limits with `EINVAL` ([`io::ErrorKind::InvalidInput`]).
///
/// Querying a socket back via [`TcpStream::keepalive`],
/// [`TcpWriteHalf::keepalive`], or [`TcpListener::keepalive`] reads the
/// socket's active kernel values when `SO_KEEPALIVE` is enabled: any field
/// left unset (`None`) when enabling keepalive is reported as the kernel's
/// current default (or prior socket value), and sub-second durations passed to
/// [`with_time`](Self::with_time) or [`with_interval`](Self::with_interval)
/// are read back truncated to whole seconds.
///
/// # Examples
///
/// ```
/// use glommio::net::TcpKeepalive;
/// use std::time::Duration;
///
/// let keepalive = TcpKeepalive::new()
///     .with_time(Duration::from_secs(60))
///     .with_interval(Duration::from_secs(10))
///     .with_retries(5);
/// assert_eq!(keepalive.time(), Some(Duration::from_secs(60)));
/// assert_eq!(keepalive.interval(), Some(Duration::from_secs(10)));
/// assert_eq!(keepalive.retries(), Some(5));
/// ```
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TcpKeepalive {
    time: Option<Duration>,
    interval: Option<Duration>,
    retries: Option<u32>,
}

impl TcpKeepalive {
    /// Creates an empty keepalive configuration that enables `SO_KEEPALIVE`
    /// using the socket's existing kernel parameters.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            time: None,
            interval: None,
            retries: None,
        }
    }

    /// Sets the idle duration before the first keepalive probe is sent
    /// (`TCP_KEEPIDLE`).
    ///
    /// Linux measures this option in whole seconds; sub-second parts are
    /// truncated, and values outside `1..=32767` seconds are rejected with
    /// [`io::ErrorKind::InvalidInput`].
    #[must_use]
    pub const fn with_time(mut self, time: Duration) -> Self {
        self.time = Some(time);
        self
    }

    /// Sets the interval between consecutive keepalive probes
    /// (`TCP_KEEPINTVL`).
    ///
    /// Linux measures this option in whole seconds; sub-second parts are
    /// truncated, and values outside `1..=32767` seconds are rejected with
    /// [`io::ErrorKind::InvalidInput`].
    #[must_use]
    pub const fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = Some(interval);
        self
    }

    /// Sets the number of unacknowledged keepalive probes before the
    /// connection is dropped (`TCP_KEEPCNT`).
    ///
    /// Values outside `1..=127` are rejected with
    /// [`io::ErrorKind::InvalidInput`].
    #[must_use]
    pub const fn with_retries(mut self, retries: u32) -> Self {
        self.retries = Some(retries);
        self
    }

    /// Returns the configured idle duration (`TCP_KEEPIDLE`), if set.
    pub const fn time(&self) -> Option<Duration> {
        self.time
    }

    /// Returns the configured probe interval (`TCP_KEEPINTVL`), if set.
    pub const fn interval(&self) -> Option<Duration> {
        self.interval
    }

    /// Returns the configured probe retry count (`TCP_KEEPCNT`), if set.
    pub const fn retries(&self) -> Option<u32> {
        self.retries
    }
}

/// Linux kernel upper bound for `TCP_KEEPIDLE` (`MAX_TCP_KEEPIDLE`, 32767 s).
const MAX_TCP_KEEPIDLE_SECS: u64 = 32_767;

/// Linux kernel upper bound for `TCP_KEEPINTVL` (`MAX_TCP_KEEPINTVL`, 32767 s).
const MAX_TCP_KEEPINTVL_SECS: u64 = 32_767;

/// Linux kernel upper bound for `TCP_KEEPCNT` (`MAX_TCP_KEEPCNT`, 127 probes).
const MAX_TCP_KEEPCNT: u32 = 127;

/// Validates every configured field of `keepalive` against Linux kernel bounds
/// (`1..=32767` seconds for `TCP_KEEPIDLE`/`TCP_KEEPINTVL` and `1..=127` for
/// `TCP_KEEPCNT`) before touching socket state, preventing partial `setsockopt`
/// mutation on invalid parameters.
pub(crate) fn validate_tcp_keepalive(
    keepalive: TcpKeepalive,
) -> io::Result<(
    Option<libc::c_int>,
    Option<libc::c_int>,
    Option<libc::c_int>,
)> {
    let parse_secs = |dur: Duration, max: u64, label: &str| -> io::Result<libc::c_int> {
        let secs = dur.as_secs();
        if secs == 0 || secs > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("TCP keepalive {label} must be between 1 and {max} seconds"),
            ));
        }
        Ok(secs as libc::c_int)
    };

    let time = keepalive
        .time
        .map(|d| parse_secs(d, MAX_TCP_KEEPIDLE_SECS, "time"))
        .transpose()?;
    let interval = keepalive
        .interval
        .map(|d| parse_secs(d, MAX_TCP_KEEPINTVL_SECS, "interval"))
        .transpose()?;
    let retries = keepalive
        .retries
        .map(|r| {
            if r == 0 || r > MAX_TCP_KEEPCNT {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("TCP keepalive retries must be between 1 and {MAX_TCP_KEEPCNT}"),
                ));
            }
            Ok(r as libc::c_int)
        })
        .transpose()?;

    Ok((time, interval, retries))
}

/// Calls `setsockopt(2)` with an integer `c_int` option value on `fd`.
///
/// # Safety
///
/// `fd` is borrowed as a live descriptor via [`BorrowedFd`], and `&value` is a
/// valid aligned pointer to `size_of::<libc::c_int>()` initialized bytes for
/// the duration of the syscall.
fn set_sockopt_int(
    fd: BorrowedFd<'_>,
    level: libc::c_int,
    name: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    let ret = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            name,
            (&value as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Calls `getsockopt(2)` for an integer `c_int` option value on `fd`.
///
/// # Safety
///
/// `fd` is borrowed as a live descriptor via [`BorrowedFd`], `&mut value` is a
/// valid writable aligned pointer to `size_of::<libc::c_int>()` bytes, and
/// `len` is initialized to that exact byte size.
fn get_sockopt_int(
    fd: BorrowedFd<'_>,
    level: libc::c_int,
    name: libc::c_int,
) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let ret = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            level,
            name,
            (&mut value as *mut libc::c_int).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if ret == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Applies or disables `SO_KEEPALIVE` and its TCP parameters on `fd`.
///
/// Validates all parameters up front and sets `TCP_KEEPIDLE`, `TCP_KEEPINTVL`,
/// and `TCP_KEEPCNT` before enabling `SO_KEEPALIVE` so a rejected parameter
/// never leaves `SO_KEEPALIVE` unexpectedly turned on.
pub(crate) fn set_tcp_keepalive(
    fd: BorrowedFd<'_>,
    keepalive: Option<TcpKeepalive>,
) -> io::Result<()> {
    let Some(keepalive) = keepalive else {
        return set_sockopt_int(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, 0);
    };

    let (time, interval, retries) = validate_tcp_keepalive(keepalive)?;
    if let Some(secs) = time {
        set_sockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, secs)?;
    }
    if let Some(secs) = interval {
        set_sockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, secs)?;
    }
    if let Some(cnt) = retries {
        set_sockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT, cnt)?;
    }
    set_sockopt_int(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1)
}

/// Queries `SO_KEEPALIVE` on `fd`, returning `Ok(None)` when disabled or
/// `Ok(Some(TcpKeepalive))` populated with the active kernel parameters.
pub(crate) fn get_tcp_keepalive(fd: BorrowedFd<'_>) -> io::Result<Option<TcpKeepalive>> {
    if get_sockopt_int(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE)? == 0 {
        return Ok(None);
    }
    let idle = get_sockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_KEEPIDLE)?;
    let interval = get_sockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL)?;
    let retries = get_sockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT)?;
    Ok(Some(
        TcpKeepalive::new()
            .with_time(Duration::from_secs(idle as u64))
            .with_interval(Duration::from_secs(interval as u64))
            .with_retries(retries as u32),
    ))
}

#[derive(Debug)]
/// A TCP socket server, listening for connections.
///
/// After creating a TcpListener by binding it to a socket address, it listens
/// for incoming TCP connections. These can be accepted by calling [`accept`] or
/// [`shared_accept`], or by iterating over the Incoming iterator returned by
/// [`incoming`].
///
/// A good networking architecture within a thread-per-core model needs to take
/// into account parallelism and spawn work into multiple executors. If
/// everything happens inside the same Executor, then at most one thread is
/// used. Sometimes this is what you want: you may want to dedicate a CPU
/// entirely for networking, or even use specialized ports for each CPU of the
/// application, but most likely it isn't.
///
/// There are two approaches to load balancing possible with the `TcpListener`:
///
/// * By default, the ReusePort flag is set in the socket automatically. The OS
///   already provides some load balancing capabilities with that so you can
///   simply [`bind`] to the same address from many executors. Any other socket
///   of the same user can join the port the same way; a listener built by
///   [`TcpListenerBuilder`] with [`reuse_port(false)`] keeps it to itself.
///
/// * If that is insufficient or otherwise not desirable, it is possible to use
///   [`shared_accept`] instead of [`accept`]: that returns an object that
///   implements [`Send`]. You can then use a [`shared_channel`] to send the
///   accepted connection into multiple executors. The object returned by
///   [`shared_accept`] can then be bound to its executor with
///   [`bind_to_executor`], at which point it becomes a standard [`TcpStream`].
///
/// Relying on the OS is definitely simpler, but which approach is better
/// depends on the specific needs of your application.
///
/// The socket will be closed when the value is dropped.
///
/// [`accept`]: TcpListener::accept
/// [`shared_accept`]: TcpListener::shared_accept
/// [`bind`]: TcpListener::bind
/// [`incoming`]: TcpListener::incoming
/// [`bind_to_executor`]: AcceptedTcpStream::bind_to_executor
/// [`reuse_port(false)`]: TcpListenerBuilder::reuse_port
/// [`Send`]: https://doc.rust-lang.org/std/marker/trait.Send.html
/// [`shared_channel`]: ../channels/shared_channel/index.html
pub struct TcpListener {
    reactor: Weak<Reactor>,
    listener: net::TcpListener,
    current_source: RefCell<Option<Source>>,
    immediate: ImmediateAccepts,
}

/// Options for binding a [`TcpListener`], for when the defaults of
/// [`TcpListener::bind`] do not fit.
///
/// The defaults are those of [`TcpListener::bind`]: `SO_REUSEPORT` and
/// `SO_REUSEADDR` set, and a backlog of 1024. The builder holds no address,
/// so one value can be copied into every executor and bound there.
///
/// # Examples
///
/// ```
/// use glommio::{net::TcpListenerBuilder, LocalExecutor};
///
/// let ex = LocalExecutor::default();
/// ex.run(async move {
///     let listener = TcpListenerBuilder::new()
///         .reuse_port(false)
///         .backlog(4096)
///         .bind("127.0.0.1:0")
///         .unwrap();
///     println!("Listening on {}", listener.local_addr().unwrap());
/// });
/// ```
#[derive(Debug, Clone, Copy)]
pub struct TcpListenerBuilder {
    reuse_port: bool,
    reuse_address: bool,
    backlog: u32,
    keepalive: Option<TcpKeepalive>,
}

impl Default for TcpListenerBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl TcpListenerBuilder {
    /// Creates a builder with the defaults of [`TcpListener::bind`].
    #[must_use = "the builder does nothing until it is bound"]
    pub fn new() -> Self {
        Self {
            reuse_port: true,
            reuse_address: true,
            backlog: 1024,
            keepalive: None,
        }
    }

    /// Whether to set `SO_REUSEPORT`, on by default.
    ///
    /// With it set, every executor can bind the same address and the kernel
    /// spreads connections across them. So can any other socket of the same
    /// user that sets it, in this process or another, and it then takes a
    /// share of the connections. Turn it off for a listener that must own its
    /// port: a later bind to the port then fails with `EADDRINUSE`, and
    /// connections can be spread with [`TcpListener::shared_accept`] instead.
    #[must_use = "the builder does nothing until it is bound"]
    pub fn reuse_port(mut self, reuse_port: bool) -> Self {
        self.reuse_port = reuse_port;
        self
    }

    /// Whether to set `SO_REUSEADDR`, on by default as in
    /// [`std::net::TcpListener::bind`].
    ///
    /// It lets the listener bind a port that connections of an earlier
    /// listener still hold in `TIME_WAIT`, so a restarted server does not
    /// have to wait them out. `SO_REUSEPORT` allows that on its own, so this
    /// matters for a listener built with [`reuse_port(false)`]. It does not
    /// let two listeners share a port.
    ///
    /// [`reuse_port(false)`]: TcpListenerBuilder::reuse_port
    #[must_use = "the builder does nothing until it is bound"]
    pub fn reuse_address(mut self, reuse_address: bool) -> Self {
        self.reuse_address = reuse_address;
        self
    }

    /// The length of the queue of connections waiting to be accepted, 1024 by
    /// default.
    ///
    /// The kernel caps it at `net.core.somaxconn`.
    #[must_use = "the builder does nothing until it is bound"]
    pub fn backlog(mut self, backlog: u32) -> Self {
        self.backlog = backlog;
        self
    }

    /// TCP keepalive configuration to set on the listening socket before
    /// `listen(2)`, inherited by every connection accepted from it on Linux.
    ///
    /// Off (`None`) by default.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{
    ///     net::{TcpKeepalive, TcpListenerBuilder},
    ///     LocalExecutor,
    /// };
    /// use std::time::Duration;
    ///
    /// LocalExecutor::default().run(async {
    ///     let ka = TcpKeepalive::new()
    ///         .with_time(Duration::from_secs(60))
    ///         .with_interval(Duration::from_secs(10))
    ///         .with_retries(5);
    ///     let listener = TcpListenerBuilder::new()
    ///         .keepalive(Some(ka))
    ///         .bind("127.0.0.1:0")
    ///         .unwrap();
    ///     assert_eq!(listener.keepalive().unwrap(), Some(ka));
    /// });
    /// ```
    #[must_use = "the builder does nothing until it is bound"]
    pub fn keepalive(mut self, keepalive: Option<TcpKeepalive>) -> Self {
        self.keepalive = keepalive;
        self
    }

    /// Creates a TCP listener bound to `addr` with these options.
    ///
    /// Binding with port number 0 will request an available port from the OS.
    ///
    /// If `addr` yields multiple addresses, `bind` will be attempted with each
    /// of the addresses until one succeeds and returns the bound listener. If
    /// none of the addresses succeed in creating a listener, the error
    /// returned from the last attempt (the last address) is returned. If
    /// `addr` yields no addresses, an [`io::ErrorKind::InvalidInput`] error is
    /// returned.
    ///
    /// The socket is non-blocking whatever the options, since an accept is
    /// first tried directly and a blocking one would park the executor.
    ///
    /// Note that `bind` takes [`std::net::ToSocketAddrs`] (not
    /// [`crate::net::ToSocketAddrs`]) and resolves non-literal hostnames
    /// synchronously through glibc on the executor thread; pass a parsed
    /// [`SocketAddr`] or IP literal to avoid blocking.
    pub fn bind<A: StdToSocketAddrs>(&self, addr: A) -> Result<TcpListener> {
        if let Some(keepalive) = self.keepalive {
            validate_tcp_keepalive(keepalive)?;
        }
        let addrs = addr.to_socket_addrs()?;
        let mut last_err = None;
        for addr in addrs {
            match self.bind_one(addr) {
                Ok(listener) => return Ok(listener),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(empty_addr_error).into())
    }

    fn bind_one(&self, addr: SocketAddr) -> io::Result<TcpListener> {
        let domain = if addr.is_ipv6() {
            Domain::IPV6
        } else {
            Domain::IPV4
        };
        let sk = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        let addr = socket2::SockAddr::from(addr);
        sk.set_reuse_port(self.reuse_port)?;
        sk.set_reuse_address(self.reuse_address)?;
        if let Some(keepalive) = self.keepalive {
            set_tcp_keepalive(sk.as_fd(), Some(keepalive))?;
        }
        sk.set_nonblocking(true)?;
        sk.bind(&addr)?;
        sk.listen(i32::try_from(self.backlog).unwrap_or(i32::MAX))?;
        let listener = sk.into();

        Ok(TcpListener {
            reactor: Rc::downgrade(&crate::executor().reactor()),
            listener,
            current_source: Default::default(),
            immediate: Default::default(),
        })
    }
}

impl FromRawFd for TcpListener {
    /// Convert an already bound and listening RawFd into a TcpListener
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
        let sk = Socket::from_raw_fd(fd);
        // The caller built this fd, so it may not be non-blocking yet.
        sk.set_nonblocking(true)
            .expect("failed to put the listener in non-blocking mode");
        let listener = sk.into();

        TcpListener {
            reactor: Rc::downgrade(&crate::executor().reactor()),
            listener,
            current_source: Default::default(),
            immediate: Default::default(),
        }
    }
}

impl AsRawFd for TcpListener {
    fn as_raw_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }
}

impl AsFd for TcpListener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }
}

impl TcpListener {
    /// Creates a TCP listener bound to the specified address.
    ///
    /// Binding with port number 0 will request an available port from the OS.
    ///
    /// If `addr` yields multiple addresses, `bind` will be attempted with each
    /// of the addresses until one succeeds and returns the bound listener. If
    /// none of the addresses succeed in creating a listener, the error
    /// returned from the last attempt (the last address) is returned. If
    /// `addr` yields no addresses, an [`io::ErrorKind::InvalidInput`] error is
    /// returned.
    ///
    /// This method sets the ReusePort option in the bound socket, so it is
    /// designed to be called from multiple executors to achieve
    /// parallelism. It also sets ReuseAddr and a backlog of 1024. To change
    /// any of these, use [`TcpListenerBuilder`].
    ///
    /// Note that `bind` takes [`std::net::ToSocketAddrs`] (not
    /// [`crate::net::ToSocketAddrs`]) and resolves non-literal hostnames
    /// synchronously through glibc on the executor thread; pass a parsed
    /// [`SocketAddr`] or IP literal to avoid blocking.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{net::TcpListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = TcpListener::bind("127.0.0.1:8000").unwrap();
    ///     println!("Listening on {}", listener.local_addr().unwrap());
    /// });
    /// ```
    pub fn bind<A: StdToSocketAddrs>(addr: A) -> Result<TcpListener> {
        TcpListenerBuilder::new().bind(addr)
    }

    /// Accepts a new incoming TCP connection and allows the result to be sent
    /// to a foreign executor
    ///
    /// This is similar to [`accept`], except it returns an
    /// [`AcceptedTcpStream`] instead of a [`TcpStream`].
    /// [`AcceptedTcpStream`] implements [`Send`], so it can be safely sent
    /// for processing over a shared channel to a different executor.
    ///
    /// This is useful when the user wants to do her own load balancing across
    /// multiple executors instead of relying on the load balancing the OS
    /// would do with the ReusePort property of the bound socket.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::TcpListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = TcpListener::bind("127.0.0.1:8000").unwrap();
    ///     let stream = listener.shared_accept().await.unwrap();
    /// });
    /// ```
    ///
    /// [`accept`]: TcpListener::accept
    /// [`AcceptedTcpStream`]: struct.AcceptedTcpStream.html
    /// [`TcpStream`]: struct.TcpStream.html
    /// [`Send`]: https://doc.rust-lang.org/std/marker/trait.Send.html
    pub async fn shared_accept(&self) -> Result<AcceptedTcpStream> {
        if let Some(source) = self.current_source.take() {
            /// Restores an adopted `poll_shared_accept` source to the listener
            /// if this future is dropped before completion, or wakes its
            /// waiters before dropping it if another source replaced it.
            struct AdoptedAcceptGuard<'a> {
                slot: &'a RefCell<Option<Source>>,
                source: Option<Source>,
            }

            impl Drop for AdoptedAcceptGuard<'_> {
                fn drop(&mut self) {
                    let Some(source) = self.source.take() else {
                        return;
                    };
                    let mut slot = self.slot.borrow_mut();
                    if slot.is_none() {
                        *slot = Some(source);
                        return;
                    }
                    drop(slot);
                    source.wake_waiters();
                }
            }

            let mut guard = AdoptedAcceptGuard {
                slot: &self.current_source,
                source: Some(source),
            };
            let res = poll_fn(|cx| guard.source.as_ref().unwrap().poll_collect_fd_unique(cx)).await;
            guard.source = None;
            return Ok(AcceptedTcpStream { fd: res? });
        }
        let reactor = self.reactor.upgrade().unwrap();
        if let Some(fd) = self.immediate.accept(&reactor, self.listener.as_fd()) {
            return Ok(AcceptedTcpStream { fd: fd? });
        }
        let source = reactor.accept(self.listener.as_raw_fd());
        let fd = source.collect_fd().await?;
        Ok(AcceptedTcpStream { fd })
    }

    /// Poll version of [`shared_accept`].
    ///
    /// Unlike a fresh [`shared_accept`] or [`accept`] call (which cancels its
    /// request when the future is dropped), a pending accept operation started
    /// by `poll_shared_accept` stays attached to the listener until polled to
    /// completion, adopted by [`shared_accept`], or dropped with the listener.
    /// If [`shared_accept`] or [`accept`] adopts a pending `poll_shared_accept`
    /// request and is dropped while the listener slot is still empty, that
    /// adopted request is restored to the listener and remains active. Prefer a
    /// fresh [`shared_accept`] or [`accept`] call when cancelling an in-flight
    /// accept.
    ///
    /// [`shared_accept`]: TcpListener::shared_accept
    /// [`accept`]: TcpListener::accept
    pub fn poll_shared_accept(&self, cx: &mut Context<'_>) -> Poll<Result<AcceptedTcpStream>> {
        let mut poll_source = |source: Source| match source.poll_collect_fd_unique(cx) {
            Poll::Ready(Ok(fd)) => Poll::Ready(Ok(AcceptedTcpStream { fd })),
            Poll::Ready(Err(err)) => Poll::Ready(Err(GlommioError::IoError(err))),
            Poll::Pending => {
                *self.current_source.borrow_mut() = Some(source);
                Poll::Pending
            }
        };
        match self.current_source.take() {
            Some(source) => poll_source(source),
            None => {
                let reactor = self.reactor.upgrade().unwrap();
                let fd = self.listener.as_fd();
                match self.immediate.accept(&reactor, fd) {
                    Some(r) => match r {
                        Ok(fd) => Poll::Ready(Ok(AcceptedTcpStream { fd })),
                        Err(err) => Poll::Ready(Err(GlommioError::IoError(err))),
                    },
                    None => {
                        let source = reactor.accept(self.listener.as_raw_fd());
                        poll_source(source)
                    }
                }
            }
        }
    }

    /// Accepts a new incoming TCP connection in this executor
    ///
    /// This is similar to calling [`shared_accept`] and [`bind_to_executor`] in
    /// a single operation.
    ///
    /// If this connection once accepted is to be handled by the same executor
    /// in which it was accepted, this version is preferred.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use futures_lite::stream::StreamExt;
    /// use glommio::{net::TcpListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = TcpListener::bind("127.0.0.1:8000").unwrap();
    ///     let stream = listener.accept().await.unwrap();
    ///     println!("Accepted client: {:?}", stream.local_addr());
    /// });
    /// ```
    ///
    /// [`shared_accept`]: TcpListener::accept
    /// [`bind_to_executor`]: AcceptedTcpStream::bind_to_executor
    pub async fn accept(&self) -> Result<TcpStream> {
        let a = self.shared_accept().await?;
        Ok(a.bind_to_executor())
    }

    /// Poll version of [`accept`].
    ///
    /// [`accept`]: TcpListener::accept
    pub fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<Result<TcpStream>> {
        match ready!(self.poll_shared_accept(cx)) {
            Ok(a) => {
                let a = a.bind_to_executor();
                Poll::Ready(Ok(a))
            }
            Err(err) => Poll::Ready(Err(err)),
        }
    }

    /// Creates a stream of incoming connections
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use futures_lite::stream::StreamExt;
    /// use glommio::{net::TcpListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = TcpListener::bind("127.0.0.1:8000").unwrap();
    ///     let mut incoming = listener.incoming();
    ///     while let Some(conn) = incoming.next().await {
    ///         println!("Accepted client: {conn:?}");
    ///     }
    /// });
    /// ```
    pub fn incoming(&self) -> impl Stream<Item = Result<TcpStream>> + Unpin + '_ {
        Box::pin(stream::unfold(self, |listener| async move {
            let res = listener.accept().await;
            Some((res, listener))
        }))
    }

    /// Returns the socket address of the local half of this TCP connection.
    ///
    /// # Examples
    /// ```no_run
    /// use glommio::{net::TcpListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = TcpListener::bind("127.0.0.1:8000").unwrap();
    ///     println!("Listening on {}", listener.local_addr().unwrap());
    /// });
    /// ```
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    /// Gets the value of the `IP_TTL` option for this socket.
    ///
    /// This option configures the time-to-live field that is used in every
    /// packet sent from this socket.
    ///
    /// # Examples
    /// ```no_run
    /// use glommio::{net::TcpListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = TcpListener::bind("127.0.0.1:8000").unwrap();
    ///
    ///     listener.set_ttl(100).expect("could not set TTL");
    ///     assert_eq!(listener.ttl().unwrap(), 100);
    /// });
    /// ```
    pub fn ttl(&self) -> Result<u32> {
        Ok(self.listener.ttl()?)
    }

    /// Sets the value of the `IP_TTL` option for this socket.
    ///
    /// This option configures the time-to-live field that is used in every
    /// packet sent from this socket.
    ///
    /// # Examples
    /// ```no_run
    /// use glommio::{net::TcpListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = TcpListener::bind("127.0.0.1:8000").unwrap();
    ///
    ///     listener.set_ttl(100).expect("could not set TTL");
    ///     assert_eq!(listener.ttl().unwrap(), 100);
    /// });
    /// ```
    pub fn set_ttl(&self, ttl: u32) -> Result<()> {
        Ok(self.listener.set_ttl(ttl)?)
    }

    /// Enables or disables TCP keepalive probes on this listening socket.
    ///
    /// On Linux, connections subsequently accepted from this listener inherit
    /// these keepalive settings. Passing `None` disables `SO_KEEPALIVE`.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{
    ///     net::{TcpKeepalive, TcpListener},
    ///     LocalExecutor,
    /// };
    /// use std::time::Duration;
    ///
    /// LocalExecutor::default().run(async {
    ///     let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ///     let ka = TcpKeepalive::new()
    ///         .with_time(Duration::from_secs(60))
    ///         .with_interval(Duration::from_secs(10))
    ///         .with_retries(5);
    ///     listener.set_keepalive(Some(ka)).unwrap();
    ///     assert_eq!(listener.keepalive().unwrap(), Some(ka));
    ///     listener.set_keepalive(None).unwrap();
    ///     assert_eq!(listener.keepalive().unwrap(), None);
    /// });
    /// ```
    pub fn set_keepalive(&self, keepalive: Option<TcpKeepalive>) -> Result<()> {
        Ok(set_tcp_keepalive(self.listener.as_fd(), keepalive)?)
    }

    /// Returns the active TCP keepalive configuration on this listening
    /// socket, or `None` if `SO_KEEPALIVE` is disabled.
    ///
    /// When `SO_KEEPALIVE` is enabled, all fields are populated from the
    /// kernel's current `TCP_KEEPIDLE`, `TCP_KEEPINTVL`, and `TCP_KEEPCNT`
    /// values (including OS defaults for any fields left unset, with
    /// sub-second durations truncated to whole seconds).
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{
    ///     net::{TcpKeepalive, TcpListener},
    ///     LocalExecutor,
    /// };
    /// use std::time::Duration;
    ///
    /// LocalExecutor::default().run(async {
    ///     let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ///     assert_eq!(listener.keepalive().unwrap(), None);
    ///     let ka = TcpKeepalive::new()
    ///         .with_time(Duration::from_secs(30))
    ///         .with_interval(Duration::from_secs(5))
    ///         .with_retries(4);
    ///     listener.set_keepalive(Some(ka)).unwrap();
    ///     assert_eq!(listener.keepalive().unwrap(), Some(ka));
    /// });
    /// ```
    pub fn keepalive(&self) -> Result<Option<TcpKeepalive>> {
        Ok(get_tcp_keepalive(self.listener.as_fd())?)
    }
}

#[derive(Copy, Clone, Debug)]
/// An Accepted Tcp connection that can be moved to a different executor
///
/// This is useful in situations where the load balancing provided by the
/// Operating System through ReusePort is not desirable. The user can accept the
/// connection in one executor through [`shared_accept`] which returns an
/// AcceptedTcpStream.
///
/// Once the `AcceptedTcpStream` arrives at its destination it can then be made
/// active with [`bind_to_executor`]
///
/// # Bind it exactly once
///
/// This type is `Copy` over a raw file descriptor and does not own it.
/// Nothing closes the descriptor until [`bind_to_executor`] turns it into a
/// [`TcpStream`], which closes it when dropped, so bind each accepted stream
/// exactly once. Binding two copies closes the descriptor twice, and the
/// second close can hit an unrelated file or socket that has since been given
/// the same number. Dropping one without binding it leaks the descriptor.
/// Sending it to another executor leaves a copy behind, which must not be
/// bound or used afterwards.
///
/// This is slated to change in 0.13, when the type will own its descriptor
/// and stop being `Copy`.
///
/// [`shared_accept`]: TcpListener::shared_accept
/// [`bind_to_executor`]: AcceptedTcpStream::bind_to_executor
pub struct AcceptedTcpStream {
    fd: RawFd,
}

impl AcceptedTcpStream {
    /// Returns the socket address of the remote peer
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        let fd = unsafe { std::os::unix::io::BorrowedFd::borrow_raw(self.fd) };
        let sock_addr = socket2::SockRef::from(&fd).peer_addr()?;
        Ok(sock_addr.as_socket().unwrap())
    }

    /// Binds this `AcceptedTcpStream` to the current executor
    ///
    /// This returns a [`TcpStream`] that can then be used normally
    ///
    /// # Examples
    /// ```no_run
    /// use glommio::{
    ///     channels::shared_channel,
    ///     net::TcpListener,
    ///     LocalExecutor,
    ///     LocalExecutorBuilder,
    /// };
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (sender, receiver) = shared_channel::new_bounded(1);
    ///     let sender = sender.connect().await;
    ///
    ///     let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ///
    ///     let accepted = listener.shared_accept().await.unwrap();
    ///     sender.try_send(accepted).unwrap();
    ///
    ///     let ex1 = LocalExecutorBuilder::default()
    ///         .spawn(move || async move {
    ///             let receiver = receiver.connect().await;
    ///             let accepted = receiver.recv().await.unwrap();
    ///             let _ = accepted.bind_to_executor();
    ///         })
    ///         .unwrap();
    ///
    ///     ex1.join().unwrap();
    /// });
    /// ```
    pub fn bind_to_executor(self) -> TcpStream {
        TcpStream {
            stream: unsafe { GlommioStream::from_raw_fd(self.fd) },
        }
    }
}

pin_project! {
    #[derive(Debug)]
    /// A Tcp Stream of bytes. This can be used with [`AsyncRead`], [`AsyncBufRead`] and
    /// [`AsyncWrite`]
    ///
    /// [`AsyncRead`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncRead.html
    /// [`AsyncBufRead`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncBufRead.html
    /// [`AsyncWrite`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncWrite.html

    pub struct TcpStream<B: RxBuf = NonBuffered> {
        stream: GlommioStream<net::TcpStream, B>
    }
}

impl From<socket2::Socket> for TcpStream {
    fn from(socket: socket2::Socket) -> TcpStream {
        Self {
            stream: GlommioStream::from(socket),
        }
    }
}

impl<B: RxBuf> AsRawFd for TcpStream<B> {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.stream().as_raw_fd()
    }
}

impl<B: RxBuf> AsFd for TcpStream<B> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.stream().as_fd()
    }
}

impl FromRawFd for TcpStream {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
        let socket = socket2::Socket::from_raw_fd(fd);
        TcpStream::from(socket)
    }
}

impl IntoRawFd for TcpStream<NonBuffered> {
    fn into_raw_fd(self) -> RawFd {
        self.stream.into_raw_fd()
    }
}

impl TcpStream<NonBuffered> {
    /// Converts this TcpStream back into an AcceptedTcpStream that can be
    /// transferred to another executor.
    ///
    /// This properly cleans up glommio internal state (reactor sources,
    /// timers) while keeping the underlying file descriptor open.
    pub fn into_accepted(self) -> AcceptedTcpStream {
        AcceptedTcpStream {
            fd: self.into_raw_fd(),
        }
    }
}

/// RFC 8305 §3 Resolution Delay: maximum time to wait for a pending `AAAA`
/// reply after `A` records arrive before starting IPv4 connection attempts.
const RESOLUTION_DELAY: Duration = Duration::from_millis(50);

/// RFC 8305 §5 default connection attempt delay between staggered Happy
/// Eyeballs attempts.
const CONNECTION_ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Upper bound on simultaneous in-flight connect sockets per Happy Eyeballs
/// call so large DNS answers cannot exhaust file descriptors.
const MAX_IN_FLIGHT_CONNECTS: usize = 8;

/// Minimum age an in-flight connect attempt must reach before transient FD or
/// buffer exhaustion (`EMFILE` / `ENFILE` / `ENOBUFS` / `ENOMEM`) below
/// [`MAX_IN_FLIGHT_CONNECTS`] is allowed to evict it.
///
/// Set comfortably above Linux's 1.0 s `TCP_TIMEOUT_INIT` initial SYN
/// retransmit interval (plus RTT/jitter) so young live attempts are not
/// cancelled on the first 250 ms stagger under tight FD limits, while still
/// allowing blackholed leading addresses to be evicted well within 3–4 s
/// connect timeouts.
const MIN_FD_PRESSURE_EVICT_AGE: Duration = Duration::from_millis(1500);

/// Short retry backoff used after evicting an in-flight connect attempt under
/// FD or kernel buffer pressure so the reactor can reap its cancellation CQE
/// and close the evicted `OwnedFd`.
const FD_PRESSURE_RETRY_DELAY: Duration = Duration::from_millis(2);

/// Maximum consecutive short retries waiting for an evicted attempt's cancel
/// CQE to retire when no further in-flight attempts remain to evict.
const MAX_FD_EVICTION_RETRIES: u8 = 8;

fn make_tcp_socket(addr: &SocketAddr) -> io::Result<Socket> {
    let domain = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    Ok(socket)
}

fn is_resource_exhausted(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
}

fn timed_out_error() -> io::Error {
    io::Error::from_raw_os_error(libc::ETIMEDOUT)
}

/// Distinguishes per-address socket creation failures (which should fail over
/// to other resolved addresses, such as `EAFNOSUPPORT` on an IPv4-only host
/// trying an IPv6 address), transient FD or buffer exhaustion (which should
/// wait while in-flight attempts are young, evict aged-out or over-cap
/// attempts, and retry after the reactor reaps cancellation CQEs), and local
/// socket option errors (which should fail immediately without retrying).
enum SocketPrepError {
    PerAddress(io::Error),
    ResourceExhausted(io::Error),
    Config(io::Error),
}

/// Interleaves IPv6 and IPv4 addresses per RFC 8305 §4 (`First Address Family
/// Count = 1`), preserving relative order within each address family and
/// starting with the family of `addrs[0]`.
fn interleave_addresses(addrs: SmallVec<[SocketAddr; 4]>) -> SmallVec<[SocketAddr; 4]> {
    if addrs.len() <= 1 {
        return addrs;
    }
    let first_is_v6 = addrs[0].is_ipv6();
    let mut primary: SmallVec<[SocketAddr; 4]> = SmallVec::new();
    let mut secondary: SmallVec<[SocketAddr; 4]> = SmallVec::new();
    for addr in addrs {
        if addr.is_ipv6() == first_is_v6 {
            primary.push(addr);
        } else {
            secondary.push(addr);
        }
    }
    let mut out = SmallVec::with_capacity(primary.len() + secondary.len());
    let max_len = primary.len().max(secondary.len());
    for i in 0..max_len {
        if let Some(&addr) = primary.get(i) {
            out.push(addr);
        }
        if let Some(&addr) = secondary.get(i) {
            out.push(addr);
        }
    }
    out
}

/// Incremental RFC 8305 §4 address-family interleaving queue for hostnames
/// whose `AAAA` and `A` responses arrive asynchronously.
///
/// Deduplicates addresses across arrivals, preserves relative order within each
/// address family, prefers IPv6 when both families are available, and
/// alternates address families after each launched connection attempt.
#[derive(Debug, Default)]
struct HappyEyeballsQueue {
    v6: VecDeque<SocketAddr>,
    v4: VecDeque<SocketAddr>,
    seen: SmallVec<[SocketAddr; 8]>,
    prefer_v6_next: bool,
    started: bool,
}

impl HappyEyeballsQueue {
    fn push(&mut self, addr: SocketAddr) {
        if self.seen.contains(&addr) {
            return;
        }
        self.seen.push(addr);
        if addr.is_ipv6() {
            self.v6.push_back(addr);
        } else {
            self.v4.push_back(addr);
        }
    }

    fn has_v6(&self) -> bool {
        !self.v6.is_empty()
    }

    fn has_v4(&self) -> bool {
        !self.v4.is_empty()
    }

    fn is_empty(&self) -> bool {
        self.v6.is_empty() && self.v4.is_empty()
    }

    fn peek_next(&self) -> Option<SocketAddr> {
        if !self.started || self.prefer_v6_next {
            self.v6
                .front()
                .copied()
                .or_else(|| self.v4.front().copied())
        } else {
            self.v4
                .front()
                .copied()
                .or_else(|| self.v6.front().copied())
        }
    }

    fn pop_next(&mut self) -> Option<SocketAddr> {
        if !self.started {
            if let Some(addr) = self.v6.pop_front() {
                self.started = true;
                self.prefer_v6_next = false;
                return Some(addr);
            }
            if let Some(addr) = self.v4.pop_front() {
                self.started = true;
                self.prefer_v6_next = true;
                return Some(addr);
            }
            return None;
        }

        if self.prefer_v6_next {
            if let Some(addr) = self.v6.pop_front() {
                self.prefer_v6_next = false;
                return Some(addr);
            }
            if let Some(addr) = self.v4.pop_front() {
                self.prefer_v6_next = true;
                return Some(addr);
            }
        } else {
            if let Some(addr) = self.v4.pop_front() {
                self.prefer_v6_next = true;
                return Some(addr);
            }
            if let Some(addr) = self.v6.pop_front() {
                self.prefer_v6_next = false;
                return Some(addr);
            }
        }
        None
    }
}

/// Computes the Happy Eyeballs stagger delay for a multi-address connect:
/// 250 ms by default per RFC 8305 §5, scaled down to `min(250 ms, rem / 2)`
/// for short remaining budgets so fallback addresses still get a chance before
/// the deadline expires. Intentionally scales below RFC 8305's 10 ms minimum
/// when the remaining budget is `< 20 ms` so tight caller timeouts can still
/// fail over to subsequent addresses.
fn happy_eyeballs_stagger(remaining_budget: Option<Duration>) -> Duration {
    match remaining_budget {
        Some(rem) => (rem / 2).min(CONNECTION_ATTEMPT_DELAY),
        None => CONNECTION_ATTEMPT_DELAY,
    }
}

/// Computes the RFC 8305 §3 Resolution Delay (50 ms by default), clamped to
/// half of any remaining connect budget so short timeouts still leave time for
/// the IPv4 connection attempt.
fn happy_eyeballs_resolution_delay(remaining_budget: Option<Duration>) -> Duration {
    match remaining_budget {
        Some(rem) => (rem / 2).min(RESOLUTION_DELAY),
        None => RESOLUTION_DELAY,
    }
}

async fn run_with_deadline<F, T>(deadline: Option<Instant>, fut: F) -> Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut fut = std::pin::pin!(fut);
    let Some(dl) = deadline else {
        return Ok(fut.await?);
    };

    let mut timer: Option<Timer> = None;
    poll_fn(|cx| {
        if Instant::now() >= dl {
            return Poll::Ready(Err(timed_out_error().into()));
        }
        if let Poll::Ready(res) = fut.as_mut().poll(cx) {
            return Poll::Ready(res.map_err(GlommioError::from));
        }
        let timer = match timer.as_mut() {
            Some(timer) => timer,
            None => {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                    return Poll::Ready(Err(timed_out_error().into()));
                };
                if rem.is_zero() {
                    return Poll::Ready(Err(timed_out_error().into()));
                }
                timer.insert(Timer::new(rem))
            }
        };
        if Pin::new(timer).poll(cx).is_ready() {
            return Poll::Ready(Err(timed_out_error().into()));
        }
        Poll::Pending
    })
    .await
}

type FamilyResolveFuture = Pin<Box<dyn Future<Output = io::Result<Vec<std::net::IpAddr>>>>>;

enum CandidateConnectOutcome {
    Connected(TcpStream),
    NotFound,
    DnsError(io::Error),
    Fatal(GlommioError<()>),
}

enum ConnectFuture {
    ImmediateErr(Option<Box<GlommioError<()>>>),
    SingleUntimed(Source),
    SingleTimed { source: Source, deadline: Instant },
    Boxed(Pin<Box<dyn Future<Output = Result<TcpStream>>>>),
}

impl Future for ConnectFuture {
    type Output = Result<TcpStream>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match &mut *self {
            Self::ImmediateErr(err) => Poll::Ready(Err(*err
                .take()
                .expect("ConnectFuture polled after completion"))),
            Self::SingleUntimed(source) => match ready!(source.poll_collect_rw(cx)) {
                Ok(_) => {
                    let socket = Socket::from(source.take_connect_fd());
                    Poll::Ready(Ok(TcpStream {
                        stream: GlommioStream::from(socket),
                    }))
                }
                Err(err) => Poll::Ready(Err(err.into())),
            },
            Self::SingleTimed { source, deadline } => {
                if Instant::now() >= *deadline {
                    return Poll::Ready(Err(timed_out_error().into()));
                }
                match ready!(source.poll_collect_rw(cx)) {
                    Ok(_) => {
                        let socket = Socket::from(source.take_connect_fd());
                        Poll::Ready(Ok(TcpStream {
                            stream: GlommioStream::from(socket),
                        }))
                    }
                    Err(err) => Poll::Ready(Err(err.into())),
                }
            }
            Self::Boxed(fut) => fut.as_mut().poll(cx),
        }
    }
}

/// Validates that a pre-connect TTL / IPv6 hop-limit value lies in `1..=255`.
///
/// Rejects `0` and values above `255` (including `u32::MAX`, which otherwise
/// casts to `-1` and resets Linux `IP_TTL` / `IPV6_UNICAST_HOPS` to the kernel
/// default instead of failing).
fn validate_ttl(ttl: u32) -> io::Result<()> {
    if !(1..=255).contains(&ttl) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "TTL / hop limit must be in 1..=255",
        ));
    }
    Ok(())
}

/// Options for opening an outbound [`TcpStream`], for when the defaults of
/// [`TcpStream::connect`] do not fit.
///
/// The builder holds no address, so one value can be copied and reused across
/// connections and executors. Socket options configured here are applied to
/// the socket before `IORING_OP_CONNECT` runs (for example so `IP_TTL` /
/// `IPV6_UNICAST_HOPS` takes effect on the initial `SYN` packet).
///
/// Connections resolve hostnames natively on the executor's `io_uring` reactor
/// via [`ToSocketAddrs`](crate::net::ToSocketAddrs) and race multiple resolved
/// addresses using RFC 8305 Happy Eyeballs.
///
/// # Examples
///
/// ```no_run
/// use glommio::{
///     net::{TcpConnector, TcpKeepalive},
///     LocalExecutor,
/// };
/// use std::time::Duration;
///
/// let ex = LocalExecutor::default();
/// ex.run(async {
///     let connector = TcpConnector::new()
///         .timeout(Some(Duration::from_secs(5)))
///         .nodelay(true)
///         .keepalive(Some(
///             TcpKeepalive::new()
///                 .with_time(Duration::from_secs(60))
///                 .with_interval(Duration::from_secs(10))
///                 .with_retries(5),
///         ));
///     let _stream = connector.connect("127.0.0.1:10000").await.unwrap();
/// });
/// ```
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TcpConnector {
    timeout: Option<Duration>,
    nodelay: Option<bool>,
    keepalive: Option<TcpKeepalive>,
    ttl: Option<u32>,
}

impl TcpConnector {
    /// Creates a connector with the defaults of [`TcpStream::connect`].
    #[must_use = "the builder does nothing until it is connected"]
    pub const fn new() -> Self {
        Self {
            timeout: None,
            nodelay: None,
            keepalive: None,
            ttl: None,
        }
    }

    /// Sets the total timeout covering DNS resolution and all connection
    /// attempts.
    ///
    /// Passing `Some(Duration::ZERO)` causes [`connect`](Self::connect) to
    /// fail immediately with [`io::ErrorKind::InvalidInput`]. Timed-out
    /// connects fail with [`GlommioError::IoError`] of kind
    /// [`io::ErrorKind::TimedOut`].
    #[must_use = "the builder does nothing until it is connected"]
    pub const fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets `TCP_NODELAY` on the socket before connecting.
    #[must_use = "the builder does nothing until it is connected"]
    pub const fn nodelay(mut self, nodelay: bool) -> Self {
        self.nodelay = Some(nodelay);
        self
    }

    /// Sets or clears TCP keepalive parameters applied to the socket before
    /// connecting.
    #[must_use = "the builder does nothing until it is connected"]
    pub const fn keepalive(mut self, keepalive: Option<TcpKeepalive>) -> Self {
        self.keepalive = keepalive;
        self
    }

    /// Sets `IP_TTL` (for IPv4 and IPv4-mapped IPv6 destinations) or
    /// `IPV6_UNICAST_HOPS` (for native IPv6 destinations) on the socket before
    /// connecting so even the initial `SYN` packet carries this hop limit.
    ///
    /// Values outside `1..=255` fail [`connect`](Self::connect) immediately
    /// with [`io::ErrorKind::InvalidInput`] before touching DNS.
    ///
    /// # Examples
    ///
    /// ```
    /// use futures_lite::future::try_zip;
    /// use glommio::{
    ///     net::{TcpConnector, TcpListener},
    ///     LocalExecutor,
    /// };
    ///
    /// LocalExecutor::default().run(async {
    ///     let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ///     let addr = listener.local_addr().unwrap();
    ///     let (_server, client) = try_zip(
    ///         listener.accept(),
    ///         TcpConnector::new().ttl(64).connect(addr),
    ///     )
    ///     .await
    ///     .unwrap();
    ///     assert_eq!(client.ttl().unwrap(), 64);
    /// });
    /// ```
    #[must_use = "the builder does nothing until it is connected"]
    pub const fn ttl(mut self, ttl: u32) -> Self {
        self.ttl = Some(ttl);
        self
    }

    fn make_configured_socket(
        &self,
        addr: &SocketAddr,
    ) -> std::result::Result<Socket, SocketPrepError> {
        let socket = make_tcp_socket(addr).map_err(|err| {
            if is_resource_exhausted(&err) {
                SocketPrepError::ResourceExhausted(err)
            } else {
                SocketPrepError::PerAddress(err)
            }
        })?;
        if let Some(ttl) = self.ttl {
            match addr {
                SocketAddr::V4(_) => socket.set_ttl_v4(ttl),
                SocketAddr::V6(v6) if v6.ip().to_ipv4_mapped().is_some() => socket.set_ttl_v4(ttl),
                SocketAddr::V6(_) => socket.set_unicast_hops_v6(ttl),
            }
            .map_err(SocketPrepError::Config)?;
        }
        if let Some(nodelay) = self.nodelay {
            socket
                .set_tcp_nodelay(nodelay)
                .map_err(SocketPrepError::Config)?;
        }
        if let Some(keepalive) = self.keepalive {
            set_tcp_keepalive(socket.as_fd(), Some(keepalive)).map_err(SocketPrepError::Config)?;
        }
        Ok(socket)
    }

    fn start_connect_attempt(
        &self,
        reactor: &Reactor,
        addr: SocketAddr,
    ) -> std::result::Result<Source, SocketPrepError> {
        let socket = self.make_configured_socket(&addr)?;
        Ok(reactor.connect_owned(OwnedFd::from(socket), SockaddrStorage::from(addr)))
    }

    fn prepare_single_connect(
        &self,
        addr: SocketAddr,
        deadline: Option<Instant>,
    ) -> Result<Source> {
        if let Some(dl) = deadline {
            if dl
                .checked_duration_since(Instant::now())
                .is_none_or(|rem| rem.is_zero())
            {
                return Err(timed_out_error().into());
            }
        }
        let socket = match self.make_configured_socket(&addr) {
            Ok(socket) => socket,
            Err(
                SocketPrepError::PerAddress(err)
                | SocketPrepError::ResourceExhausted(err)
                | SocketPrepError::Config(err),
            ) => {
                return Err(err.into());
            }
        };
        let reactor = crate::executor().reactor();
        match deadline {
            None => Ok(reactor.connect_owned(OwnedFd::from(socket), SockaddrStorage::from(addr))),
            Some(dl) => {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                    return Err(timed_out_error().into());
                };
                if rem.is_zero() {
                    return Err(timed_out_error().into());
                }
                Ok(reactor.connect_owned_timeout(
                    OwnedFd::from(socket),
                    SockaddrStorage::from(addr),
                    rem,
                ))
            }
        }
    }

    /// Opens a TCP connection to `addr` with these options.
    ///
    /// Network DNS queries execute natively on the executor's `io_uring`
    /// reactor (with zero dedicated DNS threads), while initial and periodic
    /// `/etc/resolv.conf` and `/etc/hosts` loading runs off the executor thread
    /// on the executor's blocking thread pool. Hostname resolution drives
    /// concurrent `AAAA` and `A` queries with RFC 8305 §3 Resolution Delay
    /// (50 ms) and RFC 8305 §4–§5 Happy Eyeballs racing so a slow or
    /// blackholed address family cannot block connecting to an already-resolved
    /// family. The first connection to complete wins and all losing attempts
    /// and pending queries are cancelled cleanly without closing any FD while
    /// its `IORING_OP_CONNECT` is in flight. If every resolved address fails to
    /// connect, the last error observed is returned.
    pub async fn connect<A: AsyncToSocketAddrs>(&self, addr: A) -> Result<TcpStream> {
        let fut = (*self).prepare_connect(addr);
        fut.await
    }

    fn prepare_connect<A: AsyncToSocketAddrs>(self, addr: A) -> ConnectFuture {
        if let Some(dur) = self.timeout {
            if dur.is_zero() {
                return ConnectFuture::ImmediateErr(Some(Box::new(
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "cannot set a 0 duration timeout",
                    )
                    .into(),
                )));
            }
        }
        if let Some(ttl) = self.ttl {
            if let Err(err) = validate_ttl(ttl) {
                return ConnectFuture::ImmediateErr(Some(Box::new(err.into())));
            }
        }
        if let Some(keepalive) = self.keepalive {
            if let Err(err) = validate_tcp_keepalive(keepalive) {
                return ConnectFuture::ImmediateErr(Some(Box::new(err.into())));
            }
        }

        let deadline = self.timeout.and_then(|dur| Instant::now().checked_add(dur));
        let target = dns::resolve_addrs(&addr).into_connect_target();
        drop(addr);

        match target {
            ConnectTarget::Ready(res) => {
                let resolved = match res {
                    Ok(resolved) => resolved,
                    Err(err) => return ConnectFuture::ImmediateErr(Some(Box::new(err.into()))),
                };
                match resolved.into_single_or_many() {
                    SingleOrMany::Empty => {
                        ConnectFuture::ImmediateErr(Some(Box::new(empty_addr_error().into())))
                    }
                    SingleOrMany::One(addr) => match self.prepare_single_connect(addr, deadline) {
                        Ok(source) => match deadline {
                            None => ConnectFuture::SingleUntimed(source),
                            Some(deadline) => ConnectFuture::SingleTimed { source, deadline },
                        },
                        Err(err) => ConnectFuture::ImmediateErr(Some(Box::new(err))),
                    },
                    SingleOrMany::Many(addrs) => {
                        ConnectFuture::Boxed(Box::pin(self.connect_happy_eyeballs(addrs, deadline)))
                    }
                }
            }
            ConnectTarget::Hostname { host, port } => {
                ConnectFuture::Boxed(Box::pin(self.connect_hostname(host, port, deadline)))
            }
        }
    }

    async fn connect_hostname(
        self,
        host: String,
        port: u16,
        deadline: Option<Instant>,
    ) -> Result<TcpStream> {
        let reactor = crate::executor().reactor();
        let plan = run_with_deadline(deadline, dns::prepare_hostname_connect(host, port)).await?;
        match plan {
            HostnameConnectPlan::Immediate(resolved) => {
                self.connect_resolved(resolved, deadline).await
            }
            HostnameConnectPlan::Network {
                resolver,
                cfg,
                root_name,
                candidates,
                host: _host,
                port,
            } => {
                let mut remembered_dns_err: Option<io::Error> = None;
                for candidate in candidates {
                    if candidate != root_name {
                        if let Some(resolved) = cfg.lookup_hosts(&candidate, port) {
                            return self.connect_resolved(resolved, deadline).await;
                        }
                    }
                    match self
                        .connect_candidate_incremental(
                            &reactor, &resolver, &cfg, &candidate, port, deadline,
                        )
                        .await
                    {
                        CandidateConnectOutcome::Connected(stream) => return Ok(stream),
                        CandidateConnectOutcome::NotFound => continue,
                        CandidateConnectOutcome::DnsError(err) => {
                            if remembered_dns_err.is_none() {
                                remembered_dns_err = Some(err);
                            }
                            continue;
                        }
                        CandidateConnectOutcome::Fatal(err) => return Err(err),
                    }
                }
                if let Some(err) = remembered_dns_err {
                    return Err(err.into());
                }
                Err(io::Error::other(dns::DnsError::NoRecords).into())
            }
        }
    }

    async fn connect_resolved(
        self,
        resolved: dns::ResolvedAddrs,
        deadline: Option<Instant>,
    ) -> Result<TcpStream> {
        match resolved.into_single_or_many() {
            SingleOrMany::Empty => Err(empty_addr_error().into()),
            SingleOrMany::One(addr) => {
                let source = self.prepare_single_connect(addr, deadline)?;
                match deadline {
                    None => ConnectFuture::SingleUntimed(source).await,
                    Some(deadline) => ConnectFuture::SingleTimed { source, deadline }.await,
                }
            }
            SingleOrMany::Many(addrs) => self.connect_happy_eyeballs(addrs, deadline).await,
        }
    }

    async fn connect_candidate_incremental(
        &self,
        reactor: &Reactor,
        resolver: &Rc<RefCell<dns::ShardDnsResolver>>,
        cfg: &Rc<dns::EffectiveConfig>,
        candidate: &hickory_proto::rr::Name,
        port: u16,
        deadline: Option<Instant>,
    ) -> CandidateConnectOutcome {
        let mut deadline_timer = match deadline {
            Some(dl) => {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                    return CandidateConnectOutcome::Fatal(timed_out_error().into());
                };
                if rem.is_zero() {
                    return CandidateConnectOutcome::Fatal(timed_out_error().into());
                }
                Some(Timer::new(rem))
            }
            None => None,
        };

        let mut fut_aaaa: Option<FamilyResolveFuture> = if cfg.no_aaaa() {
            None
        } else {
            Some(Box::pin(dns::resolve_candidate_family(
                Rc::clone(resolver),
                Rc::clone(cfg),
                candidate.clone(),
                true,
            )))
        };
        let mut fut_a: Option<FamilyResolveFuture> = Some(Box::pin(dns::resolve_candidate_family(
            Rc::clone(resolver),
            Rc::clone(cfg),
            candidate.clone(),
            false,
        )));

        let mut queue = HappyEyeballsQueue::default();
        let mut ever_received_addr = false;
        let mut resolution_delay_expired = fut_aaaa.is_none();
        let mut resolution_delay_timer: Option<Timer> = None;
        let mut stagger_timer: Option<Timer> = None;
        let mut fd_retry_timer: Option<Timer> = None;
        let mut evicted_awaiting_reap: u8 = 0;
        let mut active: SmallVec<[(Source, Instant); 4]> = SmallVec::new();
        let mut last_connect_err: Option<io::Error> = None;
        let mut first_dns_err: Option<io::Error> = None;

        poll_fn(|cx| loop {
            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                active.clear();
                fut_aaaa = None;
                fut_a = None;
                stagger_timer = None;
                fd_retry_timer = None;
                resolution_delay_timer = None;
                deadline_timer = None;
                return Poll::Ready(CandidateConnectOutcome::Fatal(timed_out_error().into()));
            }

            let mut i = 0;
            while i < active.len() {
                match active[i].0.poll_collect_rw(cx) {
                    Poll::Ready(Ok(_)) => {
                        let (winner, _) = active.remove(i);
                        let fd = winner.take_connect_fd();
                        active.clear();
                        fut_aaaa = None;
                        fut_a = None;
                        stagger_timer = None;
                        fd_retry_timer = None;
                        resolution_delay_timer = None;
                        deadline_timer = None;
                        return Poll::Ready(CandidateConnectOutcome::Connected(TcpStream {
                            stream: GlommioStream::from(Socket::from(fd)),
                        }));
                    }
                    Poll::Ready(Err(err)) => {
                        last_connect_err = Some(err);
                        let _ = active.remove(i);
                        stagger_timer = None;
                        fd_retry_timer = None;
                    }
                    Poll::Pending => {
                        i += 1;
                    }
                }
            }

            if let Some(fut) = fut_aaaa.as_mut() {
                if let Poll::Ready(res) = fut.as_mut().poll(cx) {
                    fut_aaaa = None;
                    resolution_delay_timer = None;
                    resolution_delay_expired = true;
                    match res {
                        Ok(ips) => {
                            for ip in ips {
                                ever_received_addr = true;
                                queue.push(SocketAddr::new(ip, port));
                            }
                        }
                        Err(err) => {
                            if first_dns_err.is_none() {
                                first_dns_err = Some(err);
                            }
                        }
                    }
                }
            }

            if let Some(fut) = fut_a.as_mut() {
                if let Poll::Ready(res) = fut.as_mut().poll(cx) {
                    fut_a = None;
                    match res {
                        Ok(ips) => {
                            for ip in ips {
                                ever_received_addr = true;
                                queue.push(SocketAddr::new(ip, port));
                            }
                        }
                        Err(err) => {
                            if first_dns_err.is_none() {
                                first_dns_err = Some(err);
                            }
                        }
                    }
                }
            }

            if active.is_empty() && queue.is_empty() && fut_aaaa.is_none() && fut_a.is_none() {
                stagger_timer = None;
                fd_retry_timer = None;
                resolution_delay_timer = None;
                deadline_timer = None;
                if !ever_received_addr {
                    return Poll::Ready(match first_dns_err.take() {
                        Some(err) => CandidateConnectOutcome::DnsError(err),
                        None => CandidateConnectOutcome::NotFound,
                    });
                }
                let err = last_connect_err.take().unwrap_or_else(empty_addr_error);
                return Poll::Ready(CandidateConnectOutcome::Fatal(err.into()));
            }

            if let Some(ref mut dl_timer) = deadline_timer {
                if Pin::new(dl_timer).poll(cx).is_ready() {
                    active.clear();
                    fut_aaaa = None;
                    fut_a = None;
                    stagger_timer = None;
                    fd_retry_timer = None;
                    resolution_delay_timer = None;
                    deadline_timer = None;
                    return Poll::Ready(CandidateConnectOutcome::Fatal(timed_out_error().into()));
                }
            }

            if let Some(ref mut retry_timer) = fd_retry_timer {
                if Pin::new(retry_timer).poll(cx).is_ready() {
                    fd_retry_timer = None;
                } else {
                    return Poll::Pending;
                }
            }

            let waiting_resolution_delay = active.is_empty()
                && !queue.has_v6()
                && queue.has_v4()
                && fut_aaaa.is_some()
                && !resolution_delay_expired;

            if waiting_resolution_delay {
                let timer = match resolution_delay_timer.as_mut() {
                    Some(timer) => timer,
                    None => {
                        let rem = deadline.and_then(|dl| dl.checked_duration_since(Instant::now()));
                        let delay = happy_eyeballs_resolution_delay(rem);
                        if delay.is_zero() {
                            resolution_delay_expired = true;
                            continue;
                        }
                        resolution_delay_timer.insert(Timer::new(delay))
                    }
                };
                if Pin::new(timer).poll(cx).is_ready() {
                    resolution_delay_timer = None;
                    resolution_delay_expired = true;
                    continue;
                }
                return Poll::Pending;
            }

            if let Some(ref mut timer) = stagger_timer {
                if active.is_empty()
                    || (queue.is_empty() && fut_aaaa.is_none() && fut_a.is_none())
                    || Pin::new(timer).poll(cx).is_ready()
                {
                    stagger_timer = None;
                }
            }

            let should_launch = !queue.is_empty() && (active.is_empty() || stagger_timer.is_none());

            if should_launch {
                let mut evicted_this_poll = false;
                if active.len() >= MAX_IN_FLIGHT_CONNECTS {
                    drop(active.remove(0));
                    evicted_this_poll = true;
                }
                let addr = queue.peek_next().expect("checked non-empty");
                match self.start_connect_attempt(reactor, addr) {
                    Ok(source) => {
                        let popped = queue.pop_next();
                        debug_assert_eq!(popped, Some(addr));
                        evicted_awaiting_reap = 0;
                        active.push((source, Instant::now()));
                        if !queue.is_empty() || fut_aaaa.is_some() || fut_a.is_some() {
                            let rem =
                                deadline.and_then(|dl| dl.checked_duration_since(Instant::now()));
                            stagger_timer = Some(Timer::new(happy_eyeballs_stagger(rem)));
                        } else {
                            stagger_timer = None;
                        }
                        continue;
                    }
                    Err(SocketPrepError::PerAddress(err)) => {
                        let popped = queue.pop_next();
                        debug_assert_eq!(popped, Some(addr));
                        evicted_awaiting_reap = 0;
                        last_connect_err = Some(err);
                        continue;
                    }
                    Err(SocketPrepError::ResourceExhausted(err)) => {
                        if evicted_this_poll {
                            evicted_awaiting_reap = MAX_FD_EVICTION_RETRIES;
                        } else if evicted_awaiting_reap > 0 {
                            evicted_awaiting_reap -= 1;
                        } else if !active.is_empty() {
                            let now = Instant::now();
                            let rem = match deadline {
                                Some(dl) => match dl.checked_duration_since(now) {
                                    Some(rem) if !rem.is_zero() => Some(rem),
                                    _ => {
                                        active.clear();
                                        fut_aaaa = None;
                                        fut_a = None;
                                        stagger_timer = None;
                                        fd_retry_timer = None;
                                        resolution_delay_timer = None;
                                        deadline_timer = None;
                                        return Poll::Ready(CandidateConnectOutcome::Fatal(
                                            timed_out_error().into(),
                                        ));
                                    }
                                },
                                None => None,
                            };
                            let stagger = happy_eyeballs_stagger(rem);
                            let min_evict_age = MIN_FD_PRESSURE_EVICT_AGE.max(stagger);
                            let age = now.saturating_duration_since(active[0].1);
                            if age >= min_evict_age {
                                drop(active.remove(0));
                                evicted_awaiting_reap = MAX_FD_EVICTION_RETRIES;
                            } else {
                                evicted_awaiting_reap = 0;
                                let wait = match rem {
                                    Some(r) => stagger.max(FD_PRESSURE_RETRY_DELAY).min(r),
                                    None => stagger,
                                };
                                let timer = stagger_timer.insert(Timer::new(wait));
                                if Pin::new(timer).poll(cx).is_ready() {
                                    stagger_timer = None;
                                    continue;
                                }
                                return Poll::Pending;
                            }
                        } else {
                            active.clear();
                            fut_aaaa = None;
                            fut_a = None;
                            stagger_timer = None;
                            fd_retry_timer = None;
                            resolution_delay_timer = None;
                            deadline_timer = None;
                            return Poll::Ready(CandidateConnectOutcome::Fatal(err.into()));
                        }
                        let retry_delay = match deadline {
                            Some(dl) => {
                                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                                    active.clear();
                                    fut_aaaa = None;
                                    fut_a = None;
                                    stagger_timer = None;
                                    fd_retry_timer = None;
                                    resolution_delay_timer = None;
                                    deadline_timer = None;
                                    return Poll::Ready(CandidateConnectOutcome::Fatal(
                                        timed_out_error().into(),
                                    ));
                                };
                                if rem.is_zero() {
                                    active.clear();
                                    fut_aaaa = None;
                                    fut_a = None;
                                    stagger_timer = None;
                                    fd_retry_timer = None;
                                    resolution_delay_timer = None;
                                    deadline_timer = None;
                                    return Poll::Ready(CandidateConnectOutcome::Fatal(
                                        timed_out_error().into(),
                                    ));
                                }
                                FD_PRESSURE_RETRY_DELAY.min(rem)
                            }
                            None => FD_PRESSURE_RETRY_DELAY,
                        };
                        let timer = fd_retry_timer.insert(Timer::new(retry_delay));
                        if Pin::new(timer).poll(cx).is_ready() {
                            fd_retry_timer = None;
                            continue;
                        }
                        return Poll::Pending;
                    }
                    Err(SocketPrepError::Config(err)) => {
                        active.clear();
                        fut_aaaa = None;
                        fut_a = None;
                        stagger_timer = None;
                        fd_retry_timer = None;
                        resolution_delay_timer = None;
                        deadline_timer = None;
                        return Poll::Ready(CandidateConnectOutcome::Fatal(err.into()));
                    }
                }
            }

            return Poll::Pending;
        })
        .await
    }

    async fn connect_happy_eyeballs(
        self,
        addrs: SmallVec<[SocketAddr; 4]>,
        deadline: Option<Instant>,
    ) -> Result<TcpStream> {
        let reactor = crate::executor().reactor();
        let addrs = interleave_addresses(addrs);
        let remaining_budget = match deadline {
            Some(dl) => {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                    return Err(timed_out_error().into());
                };
                if rem.is_zero() {
                    return Err(timed_out_error().into());
                }
                Some(rem)
            }
            None => None,
        };
        let mut deadline_timer = remaining_budget.map(Timer::new);
        let mut stagger_timer: Option<Timer> = None;
        let mut fd_retry_timer: Option<Timer> = None;
        let mut evicted_awaiting_reap: u8 = 0;
        let mut active: SmallVec<[(Source, Instant); 4]> = SmallVec::new();
        let mut next_idx: usize = 0;
        let mut last_err: Option<io::Error> = None;

        poll_fn(|cx| loop {
            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                active.clear();
                stagger_timer = None;
                fd_retry_timer = None;
                deadline_timer = None;
                return Poll::Ready(Err(timed_out_error().into()));
            }

            let mut i = 0;
            while i < active.len() {
                match active[i].0.poll_collect_rw(cx) {
                    Poll::Ready(Ok(_)) => {
                        let (winner, _) = active.remove(i);
                        let fd = winner.take_connect_fd();
                        active.clear();
                        stagger_timer = None;
                        fd_retry_timer = None;
                        deadline_timer = None;
                        return Poll::Ready(Ok(TcpStream {
                            stream: GlommioStream::from(Socket::from(fd)),
                        }));
                    }
                    Poll::Ready(Err(err)) => {
                        last_err = Some(err);
                        let _ = active.remove(i);
                        stagger_timer = None;
                        fd_retry_timer = None;
                    }
                    Poll::Pending => {
                        i += 1;
                    }
                }
            }

            if active.is_empty() && next_idx >= addrs.len() {
                stagger_timer = None;
                fd_retry_timer = None;
                deadline_timer = None;
                let err = last_err.take().unwrap_or_else(empty_addr_error);
                return Poll::Ready(Err(err.into()));
            }

            if let Some(ref mut dl_timer) = deadline_timer {
                if Pin::new(dl_timer).poll(cx).is_ready() {
                    active.clear();
                    stagger_timer = None;
                    fd_retry_timer = None;
                    deadline_timer = None;
                    return Poll::Ready(Err(timed_out_error().into()));
                }
            }

            if let Some(ref mut retry_timer) = fd_retry_timer {
                if Pin::new(retry_timer).poll(cx).is_ready() {
                    fd_retry_timer = None;
                } else {
                    return Poll::Pending;
                }
            }

            let mut should_launch = false;
            if next_idx < addrs.len() {
                if active.is_empty() {
                    stagger_timer = None;
                    should_launch = true;
                } else if let Some(ref mut timer) = stagger_timer {
                    if Pin::new(timer).poll(cx).is_ready() {
                        stagger_timer = None;
                        should_launch = true;
                    }
                } else {
                    should_launch = true;
                }
            } else {
                stagger_timer = None;
            }

            if should_launch {
                let mut evicted_this_poll = false;
                if active.len() >= MAX_IN_FLIGHT_CONNECTS {
                    drop(active.remove(0));
                    evicted_this_poll = true;
                }
                let addr = addrs[next_idx];
                match self.start_connect_attempt(&reactor, addr) {
                    Ok(source) => {
                        next_idx += 1;
                        evicted_awaiting_reap = 0;
                        active.push((source, Instant::now()));
                        if next_idx < addrs.len() {
                            let rem =
                                deadline.and_then(|dl| dl.checked_duration_since(Instant::now()));
                            stagger_timer = Some(Timer::new(happy_eyeballs_stagger(rem)));
                        } else {
                            stagger_timer = None;
                        }
                        continue;
                    }
                    Err(SocketPrepError::PerAddress(err)) => {
                        next_idx += 1;
                        evicted_awaiting_reap = 0;
                        last_err = Some(err);
                        continue;
                    }
                    Err(SocketPrepError::ResourceExhausted(err)) => {
                        if evicted_this_poll {
                            evicted_awaiting_reap = MAX_FD_EVICTION_RETRIES;
                        } else if evicted_awaiting_reap > 0 {
                            evicted_awaiting_reap -= 1;
                        } else if !active.is_empty() {
                            let now = Instant::now();
                            let rem = match deadline {
                                Some(dl) => match dl.checked_duration_since(now) {
                                    Some(rem) if !rem.is_zero() => Some(rem),
                                    _ => {
                                        active.clear();
                                        stagger_timer = None;
                                        fd_retry_timer = None;
                                        deadline_timer = None;
                                        return Poll::Ready(Err(timed_out_error().into()));
                                    }
                                },
                                None => None,
                            };
                            let stagger = happy_eyeballs_stagger(rem);
                            let min_evict_age = MIN_FD_PRESSURE_EVICT_AGE.max(stagger);
                            let age = now.saturating_duration_since(active[0].1);
                            if age >= min_evict_age {
                                drop(active.remove(0));
                                evicted_awaiting_reap = MAX_FD_EVICTION_RETRIES;
                            } else {
                                evicted_awaiting_reap = 0;
                                let wait = match rem {
                                    Some(r) => stagger.max(FD_PRESSURE_RETRY_DELAY).min(r),
                                    None => stagger,
                                };
                                let timer = stagger_timer.insert(Timer::new(wait));
                                if Pin::new(timer).poll(cx).is_ready() {
                                    stagger_timer = None;
                                    continue;
                                }
                                return Poll::Pending;
                            }
                        } else {
                            active.clear();
                            stagger_timer = None;
                            fd_retry_timer = None;
                            deadline_timer = None;
                            return Poll::Ready(Err(err.into()));
                        }
                        let retry_delay = match deadline {
                            Some(dl) => {
                                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                                    active.clear();
                                    stagger_timer = None;
                                    fd_retry_timer = None;
                                    deadline_timer = None;
                                    return Poll::Ready(Err(timed_out_error().into()));
                                };
                                if rem.is_zero() {
                                    active.clear();
                                    stagger_timer = None;
                                    fd_retry_timer = None;
                                    deadline_timer = None;
                                    return Poll::Ready(Err(timed_out_error().into()));
                                }
                                FD_PRESSURE_RETRY_DELAY.min(rem)
                            }
                            None => FD_PRESSURE_RETRY_DELAY,
                        };
                        let timer = fd_retry_timer.insert(Timer::new(retry_delay));
                        if Pin::new(timer).poll(cx).is_ready() {
                            fd_retry_timer = None;
                            continue;
                        }
                        return Poll::Pending;
                    }
                    Err(SocketPrepError::Config(err)) => {
                        active.clear();
                        stagger_timer = None;
                        fd_retry_timer = None;
                        deadline_timer = None;
                        return Poll::Ready(Err(err.into()));
                    }
                }
            }

            return Poll::Pending;
        })
        .await
    }
}

impl TcpStream {
    /// Creates a TCP connection to the specified address.
    ///
    /// Network DNS queries execute natively on the executor's `io_uring`
    /// reactor via [`ToSocketAddrs`](crate::net::ToSocketAddrs) (with zero
    /// dedicated DNS threads), while initial and periodic `/etc/resolv.conf`
    /// and `/etc/hosts` loading runs off the executor thread on the executor's
    /// blocking thread pool, and IP literals and typed socket addresses resolve
    /// immediately without network I/O. When `addr` resolves to multiple
    /// addresses, connections are attempted using RFC 8305 Happy Eyeballs; if
    /// every resolved address fails to connect, the last error observed is
    /// returned.
    ///
    /// To configure socket options (such as `TCP_NODELAY`, `SO_KEEPALIVE`, or
    /// `IP_TTL` / `IPV6_UNICAST_HOPS`) before connecting, use [`TcpConnector`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::TcpStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     TcpStream::connect("127.0.0.1:10000").await.unwrap();
    /// })
    /// ```
    pub async fn connect<A: AsyncToSocketAddrs>(addr: A) -> Result<TcpStream> {
        let fut = TcpConnector::new().prepare_connect(addr);
        fut.await
    }

    /// Creates a TCP connection to the specified address with a total timeout
    /// covering both asynchronous DNS resolution and all connection attempts.
    ///
    /// It is an error to pass a zero `Duration` to this function.
    ///
    /// Timed-out connects fail with `TimedOut`, matching
    /// [`std::net::TcpStream::connect_timeout`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::TcpStream, LocalExecutor};
    ///
    /// use std::time::Duration;
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     TcpStream::connect_timeout("127.0.0.1:10000", Duration::from_secs(10))
    ///         .await
    ///         .unwrap();
    /// })
    /// ```
    pub async fn connect_timeout<A: AsyncToSocketAddrs>(
        addr: A,
        duration: Duration,
    ) -> Result<TcpStream> {
        let fut = TcpConnector::new()
            .timeout(Some(duration))
            .prepare_connect(addr);
        fut.await
    }

    /// Creates a buffered TCP connection with default receive buffer.
    pub fn buffered(self) -> TcpStream<Preallocated> {
        self.buffered_with(Preallocated::default())
    }

    /// Creates a buffered TCP connection with custom receive buffer.
    pub fn buffered_with<B: Buffered>(self, buf: B) -> TcpStream<B> {
        TcpStream {
            stream: self.stream.buffered_with(buf),
        }
    }
}

impl<B: RxBuf> TcpStream<B> {
    /// Whether a multishot receive is armed, for tests outside this module.
    #[cfg(test)]
    pub(crate) fn multishot_armed(&self) -> bool {
        self.stream.multishot_armed()
    }

    /// Whether a completion-based buffered receive (`rx_source`) is pending,
    /// for tests outside this module.
    #[cfg(test)]
    pub(crate) fn rx_source_pending(&self) -> bool {
        self.stream.rx_source_pending()
    }

    /// See [`GlommioStream::multishot_parked`].
    #[cfg(test)]
    pub(crate) fn multishot_parked(&self) -> bool {
        self.stream.multishot_parked()
    }

    /// See [`GlommioStream::park_multishot`].
    #[cfg(test)]
    pub(crate) fn park_multishot(&mut self) {
        self.stream.park_multishot()
    }

    /// See [`GlommioStream::multishot_queue_snapshot`].
    #[cfg(test)]
    pub(crate) fn multishot_queue_snapshot(&self) -> (usize, Vec<u16>, usize, usize) {
        self.stream.multishot_queue_snapshot()
    }

    /// Sets the read timeout to the timeout specified.
    ///
    /// If the value specified is [`None`], then read calls will block
    /// indefinitely. An [`Err`] is returned if the zero [`Duration`] is
    /// passed to this method.
    ///
    /// Changing or clearing an already-armed timeout cancels the stream's
    /// current read timer (including one that has already expired but has not
    /// been polled yet) and wakes the parked reader so the next poll arms a
    /// fresh full duration from that poll or continues without a timer.
    /// Transitioning from [`None`] to `Some(_)` applies to subsequent reads and
    /// does not retroactively wake a reader that is already parked without a
    /// timer. Live timeout updates affect reads and subsequent
    /// [`peek`](Self::peek) calls, whereas an already-pending `peek()` keeps
    /// the duration captured when it was first polled: changing or clearing the
    /// read timeout does not cancel an in-flight `peek()` timer. Avoid calling
    /// `set_read_timeout` with a changing duration on every poll inside a poll
    /// loop, as each change cancels the armed timer and re-wakes the task.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::TcpStream, LocalExecutor};
    /// # use std::time::Duration;
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let stream = TcpStream::connect("127.0.0.1:10000").await.unwrap();
    /// stream
    ///     .set_read_timeout(Some(Duration::from_secs(1)))
    ///     .unwrap();
    /// # })
    /// ```
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> Result<()> {
        self.stream.set_read_timeout(dur)
    }

    /// Sets the write timeout to the timeout specified.
    ///
    /// If the value specified is [`None`], then write calls will block
    /// indefinitely. An [`Err`] is returned if the zero [`Duration`] is
    /// passed to this method.
    ///
    /// Changing or clearing an already-armed timeout cancels the current timer
    /// (including one that has already expired but has not been polled yet) and
    /// wakes the parked writer so the next poll arms a fresh full duration from
    /// that poll or continues without a timer. Transitioning from [`None`] to
    /// `Some(_)` applies to subsequent writes and does not retroactively wake a
    /// writer that is already parked without a timer. Avoid calling
    /// `set_write_timeout` with a changing duration on every poll inside a poll
    /// loop, as each change cancels the armed timer and re-wakes the task.
    ///
    /// ```no_run
    /// # use glommio::{net::TcpStream, LocalExecutor};
    /// # use std::time::Duration;
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let stream = TcpStream::connect("127.0.0.1:10000").await.unwrap();
    /// stream
    ///     .set_write_timeout(Some(Duration::from_secs(1)))
    ///     .unwrap();
    /// # })
    /// ```
    pub fn set_write_timeout(&self, dur: Option<Duration>) -> Result<()> {
        self.stream.set_write_timeout(dur)
    }

    /// Returns the read timeout of this socket.
    pub fn read_timeout(&self) -> Option<Duration> {
        self.stream.read_timeout()
    }

    /// Returns the write timeout of this socket.
    pub fn write_timeout(&self) -> Option<Duration> {
        self.stream.write_timeout()
    }

    /// Writes every slice in `bufs` in order, looping until all bytes are sent
    /// or an error occurs.
    ///
    /// Unlike [`AsyncWrite::poll_write_vectored`], which may perform a short
    /// write, this method loops until every non-empty [`IoSlice`] has been
    /// written. Empty slices anywhere in `bufs` are skipped, and an input with
    /// no bytes returns `Ok(())` immediately without issuing a syscall.
    ///
    /// The contents of `bufs` are unspecified after this method returns;
    /// callers must not assume `bufs` can be re-passed to resume after an
    /// error. On error or cancellation, an unknown prefix of the bytes may
    /// have been written. Respects any timeout configured with
    /// [`set_write_timeout`](Self::set_write_timeout) and returns
    /// [`io::ErrorKind::WriteZero`] if the underlying write reports `Ok(0)`
    /// while bytes remain.
    ///
    /// # Cancel safety
    ///
    /// This method is not cancel-safe: if the future is dropped before
    /// completion, an unknown prefix of `bufs` may already have been written
    /// to the socket.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::TcpStream, LocalExecutor};
    /// use std::io::IoSlice;
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let mut stream = TcpStream::connect("127.0.0.1:10000").await.unwrap();
    ///     let header = 5u32.to_be_bytes();
    ///     let body = b"hello";
    ///     let mut bufs = [IoSlice::new(&header), IoSlice::new(body)];
    ///     stream.write_all_vectored(&mut bufs).await.unwrap();
    /// });
    /// ```
    pub async fn write_all_vectored(&mut self, bufs: &mut [IoSlice<'_>]) -> io::Result<()> {
        self.stream.write_all_vectored(bufs).await
    }

    /// Shuts down the read, write, or both halves of this connection.
    pub async fn shutdown(&self, how: Shutdown) -> Result<()> {
        poll_fn(|cx| self.poll_shutdown(cx, how)).await
    }

    /// Polling version of [`shutdown`].
    ///
    /// [`shutdown`]: TcpStream::shutdown
    pub fn poll_shutdown(&self, cx: &mut Context<'_>, how: Shutdown) -> Poll<Result<()>> {
        match ready!(self.stream.poll_shutdown(cx, how)) {
            Ok(()) => Poll::Ready(Ok(())),
            Err(err) => Poll::Ready(Err(err.into())),
        }
    }

    /// Sets the value of the `TCP_NODELAY` option on this socket.
    ///
    /// If set, this option disables the Nagle algorithm. This means that
    /// segments are always sent as soon as possible, even if there is only a
    /// small amount of data. When not set, data is buffered until there is a
    /// sufficient amount to send out, thereby avoiding the frequent sending of
    /// small packets.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::TcpStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let stream = TcpStream::connect("127.0.0.1:10000").await.unwrap();
    ///     stream.set_nodelay(true).expect("set_nodelay call failed");
    /// });
    /// ```
    pub fn set_nodelay(&self, value: bool) -> Result<()> {
        self.stream.stream().set_nodelay(value).map_err(Into::into)
    }

    /// Gets the `TCP_NODELAY` option on this socket.
    ///
    /// For more information about this option, see [`TcpStream::set_nodelay`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::TcpStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let stream = TcpStream::connect("127.0.0.1:10000").await.unwrap();
    ///     stream.set_nodelay(true).expect("set_nodelay call failed");
    ///     assert_eq!(stream.nodelay().unwrap(), true);
    /// });
    /// ```
    pub fn nodelay(&self) -> Result<bool> {
        self.stream.stream().nodelay().map_err(Into::into)
    }

    /// Gets the value of the `IP_TTL` option for this socket.
    ///
    /// This option configures the time-to-live field that is used in every
    /// packet sent from this socket.
    ///
    /// # Examples
    /// ```no_run
    /// use glommio::{net::TcpStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let stream = TcpStream::connect("127.0.0.1:10000").await.unwrap();
    ///     stream.set_ttl(100).expect("could not set TTL");
    ///     assert_eq!(stream.ttl().unwrap(), 100);
    /// });
    /// ```
    pub fn ttl(&self) -> Result<u32> {
        Ok(self.stream.stream().ttl()?)
    }

    /// Sets the value of the `IP_TTL` option for this socket.
    ///
    /// This option configures the time-to-live field that is used in every
    /// packet sent from this socket.
    ///
    /// # Examples
    /// ```no_run
    /// use glommio::{net::TcpStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let stream = TcpStream::connect("127.0.0.1:10000").await.unwrap();
    ///     stream.set_ttl(100).expect("could not set TTL");
    ///     assert_eq!(stream.ttl().unwrap(), 100);
    /// });
    /// ```
    pub fn set_ttl(&self, ttl: u32) -> Result<()> {
        Ok(self.stream.stream().set_ttl(ttl)?)
    }

    /// Enables or disables TCP keepalive probes (`SO_KEEPALIVE`) and
    /// optionally configures `TCP_KEEPIDLE`, `TCP_KEEPINTVL`, and
    /// `TCP_KEEPCNT` on this socket.
    ///
    /// Passing `None` disables `SO_KEEPALIVE`. Passing `Some(keepalive)`
    /// validates every specified parameter up front, applies the TCP probe
    /// parameters before enabling `SO_KEEPALIVE`, and fails with
    /// [`io::ErrorKind::InvalidInput`] without enabling `SO_KEEPALIVE` if any
    /// parameter is rejected.
    ///
    /// # Examples
    ///
    /// ```
    /// use futures_lite::future::try_zip;
    /// use glommio::{
    ///     net::{TcpKeepalive, TcpListener, TcpStream},
    ///     LocalExecutor,
    /// };
    /// use std::time::Duration;
    ///
    /// LocalExecutor::default().run(async {
    ///     let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ///     let addr = listener.local_addr().unwrap();
    ///     let (_server, stream) = try_zip(listener.accept(), TcpStream::connect(addr))
    ///         .await
    ///         .unwrap();
    ///     let ka = TcpKeepalive::new()
    ///         .with_time(Duration::from_secs(60))
    ///         .with_interval(Duration::from_secs(10))
    ///         .with_retries(5);
    ///     stream.set_keepalive(Some(ka)).unwrap();
    ///     assert_eq!(stream.keepalive().unwrap(), Some(ka));
    ///     stream.set_keepalive(None).unwrap();
    ///     assert_eq!(stream.keepalive().unwrap(), None);
    /// });
    /// ```
    pub fn set_keepalive(&self, keepalive: Option<TcpKeepalive>) -> Result<()> {
        Ok(set_tcp_keepalive(self.stream.stream().as_fd(), keepalive)?)
    }

    /// Returns the active TCP keepalive configuration on this socket, or
    /// `None` if `SO_KEEPALIVE` is disabled.
    ///
    /// When `SO_KEEPALIVE` is enabled, all fields of the returned
    /// [`TcpKeepalive`] are populated with the kernel's current `TCP_KEEPIDLE`,
    /// `TCP_KEEPINTVL`, and `TCP_KEEPCNT` values (including OS defaults for
    /// any fields left unset, with sub-second durations truncated to whole
    /// seconds).
    pub fn keepalive(&self) -> Result<Option<TcpKeepalive>> {
        Ok(get_tcp_keepalive(self.stream.stream().as_fd())?)
    }

    /// Receives data on the socket from the remote address to which it is
    /// connected, without removing that data from the queue.
    ///
    /// On success, returns the number of bytes peeked.
    /// Successive calls return the same data. This is accomplished by passing
    /// MSG_PEEK as a flag to the underlying `recv` system call.
    pub async fn peek(&self, buf: &mut [u8]) -> Result<usize> {
        self.stream.peek(buf).await.map_err(Into::into)
    }

    /// Polls for reading bytes directly into an uninitialized slice without
    /// requiring the caller to zero-fill `buf` first.
    ///
    /// When this returns `Poll::Ready(Ok(n))`, `n <= buf.len()` and the first
    /// `n` bytes (`buf[..n]`) are guaranteed to have been initialized by this
    /// call. An empty `buf` returns `Poll::Ready(Ok(0))` immediately.
    ///
    /// Dropping or cancelling the polling future between polls, or passing a
    /// different buffer on a subsequent poll, is always sound: `buf` is never
    /// handed to an asynchronous `io_uring` submission.
    pub fn poll_read_uninit(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        self.stream.poll_read_uninit(cx, buf)
    }

    /// Reads bytes directly into an uninitialized slice and returns the
    /// initialized prefix `&mut [u8]`.
    ///
    /// This is an inherent method on `TcpStream` (not part of [`AsyncRead`]).
    /// An empty returned slice indicates end of stream (unless `buf` itself
    /// was empty).
    ///
    /// [`poll_read_uninit`](Self::poll_read_uninit) initializes every byte in
    /// the returned prefix before exposing it as `&mut [u8]` under the
    /// caller's exclusive borrow of `buf`.
    ///
    /// # Examples
    ///
    /// ```
    /// use futures_lite::{future::zip, io::AsyncWriteExt};
    /// use glommio::{
    ///     net::{TcpListener, TcpStream},
    ///     LocalExecutor,
    /// };
    /// use std::mem::MaybeUninit;
    ///
    /// LocalExecutor::default().run(async {
    ///     let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ///     let addr = listener.local_addr().unwrap();
    ///     let (server, client) = zip(listener.accept(), TcpStream::connect(addr)).await;
    ///     let (mut server, mut client) = (server.unwrap(), client.unwrap());
    ///     client.write_all(b"hello").await.unwrap();
    ///
    ///     let mut buf = [MaybeUninit::uninit(); 16];
    ///     let got = server.read_uninit(&mut buf).await.unwrap();
    ///     assert!(!got.is_empty());
    ///     assert!(b"hello".starts_with(got));
    /// });
    /// ```
    pub async fn read_uninit<'a>(
        &mut self,
        buf: &'a mut [MaybeUninit<u8>],
    ) -> io::Result<&'a mut [u8]> {
        self.stream.read_uninit(buf).await
    }

    /// Polls for reading bytes directly into `buf`'s spare capacity without
    /// zero-initializing it, advancing `buf.len()` on completion.
    ///
    /// This is an inherent method on `TcpStream` (not part of [`AsyncRead`]).
    /// If `buf` has no spare capacity (`buf.len() == buf.capacity()`), reserves
    /// room for at least 64 additional bytes before reading so that
    /// `Poll::Ready(Ok(0))` unconditionally means end of stream. Pre-reserving
    /// capacity with [`Vec::reserve`] avoids reallocation on the hot path.
    pub fn poll_read_vec(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut Vec<u8>,
    ) -> Poll<io::Result<usize>> {
        self.stream.poll_read_vec(cx, buf)
    }

    /// Reads bytes directly into `buf`'s spare capacity without
    /// zero-initializing it, advancing `buf.len()` on completion.
    ///
    /// This is an inherent method on `TcpStream` (not part of [`AsyncRead`]).
    /// If `buf` has no spare capacity (`buf.len() == buf.capacity()`), reserves
    /// room for at least 64 additional bytes before reading so that `Ok(0)`
    /// unconditionally means end of stream. Pre-reserving capacity with
    /// [`Vec::reserve`] avoids reallocation on the hot path.
    ///
    /// # Examples
    ///
    /// ```
    /// use futures_lite::{future::zip, io::AsyncWriteExt};
    /// use glommio::{
    ///     net::{TcpListener, TcpStream},
    ///     LocalExecutor,
    /// };
    ///
    /// LocalExecutor::default().run(async {
    ///     let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ///     let addr = listener.local_addr().unwrap();
    ///     let (server, client) = zip(listener.accept(), TcpStream::connect(addr)).await;
    ///     let (mut server, mut client) = (server.unwrap(), client.unwrap());
    ///     client.write_all(b"hello").await.unwrap();
    ///     client.close().await.unwrap();
    ///
    ///     let mut out = Vec::new();
    ///     while server.read_vec(&mut out).await.unwrap() > 0 {}
    ///     assert_eq!(out, b"hello");
    /// });
    /// ```
    pub async fn read_vec(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        poll_fn(|cx| self.poll_read_vec(cx, buf)).await
    }

    /// Polls for reading bytes directly into `buf`'s next uninitialized
    /// writable chunk, advancing `buf` on completion.
    ///
    /// This is an inherent method on `TcpStream` (not part of [`AsyncRead`]).
    /// Returns `Poll::Ready(Ok(0))` immediately when `buf` has no remaining
    /// writable capacity.
    #[cfg(feature = "bytes")]
    pub fn poll_read_buf<T: bytes::BufMut + ?Sized>(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut T,
    ) -> Poll<io::Result<usize>> {
        self.stream.poll_read_buf(cx, buf)
    }

    /// Reads bytes directly into `buf`'s next uninitialized writable chunk,
    /// advancing `buf` on completion.
    ///
    /// This is an inherent method on `TcpStream` (not part of [`AsyncRead`]).
    /// Returns `Ok(0)` immediately when `buf` has no remaining writable
    /// capacity (or at end of stream).
    ///
    /// # Examples
    ///
    /// ```
    /// use bytes::BytesMut;
    /// use futures_lite::{future::zip, io::AsyncWriteExt};
    /// use glommio::{
    ///     net::{TcpListener, TcpStream},
    ///     LocalExecutor,
    /// };
    ///
    /// LocalExecutor::default().run(async {
    ///     let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ///     let addr = listener.local_addr().unwrap();
    ///     let (server, client) = zip(listener.accept(), TcpStream::connect(addr)).await;
    ///     let (mut server, mut client) = (server.unwrap(), client.unwrap());
    ///     client.write_all(b"hello").await.unwrap();
    ///     client.close().await.unwrap();
    ///
    ///     let mut out = BytesMut::new();
    ///     while server.read_buf(&mut out).await.unwrap() > 0 {}
    ///     assert_eq!(&out[..], b"hello");
    /// });
    /// ```
    #[cfg(feature = "bytes")]
    pub async fn read_buf<T: bytes::BufMut + ?Sized>(&mut self, buf: &mut T) -> io::Result<usize> {
        poll_fn(|cx| self.poll_read_buf(cx, buf)).await
    }

    /// Returns the socket address of the remote peer of this TCP connection.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::TcpStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let stream = TcpStream::connect("127.0.0.1:10000").await.unwrap();
    ///     println!("My peer: {:?}", stream.peer_addr());
    /// })
    /// ```
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        self.stream.stream().peer_addr().map_err(Into::into)
    }

    /// Returns the socket address of the local half of this TCP connection.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::TcpStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let stream = TcpStream::connect("127.0.0.1:10000").await.unwrap();
    ///     println!("My peer: {:?}", stream.local_addr());
    /// })
    /// ```
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.stream.stream().local_addr().map_err(Into::into)
    }
}

impl<B: RxBuf> TcpStream<B> {
    /// Splits the stream into a read half and a write half that share the
    /// socket, so one task can read while another writes.
    ///
    /// Each half owns its direction outright: the read half keeps the receive
    /// buffer and the read timeout, the write half keeps the write timeout.
    /// Dropping one half leaves the other working; the socket closes when
    /// both are gone. [`reunite`](Self::reunite) puts the pair back together.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use futures_lite::io::{AsyncReadExt, AsyncWriteExt};
    /// use glommio::{net::TcpStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let stream = TcpStream::connect("127.0.0.1:10000").await.unwrap();
    ///     let (mut rx, mut tx) = stream.split();
    ///     let reader = glommio::spawn_local(async move {
    ///         let mut buf = [0u8; 1024];
    ///         while let Ok(n) = rx.read(&mut buf).await {
    ///             if n == 0 {
    ///                 break;
    ///             }
    ///         }
    ///     });
    ///     tx.write_all(b"hello").await.unwrap();
    ///     tx.close().await.unwrap();
    ///     reader.await;
    /// })
    /// ```
    pub fn split(self) -> (TcpReadHalf<B>, TcpWriteHalf) {
        let (rx, tx) = self.stream.split();
        (TcpReadHalf { stream: rx }, TcpWriteHalf { stream: tx })
    }

    /// Puts the two halves of a [`split`](Self::split) stream back together.
    ///
    /// Fails, returning both halves, if they come from different streams.
    #[allow(
        clippy::result_large_err,
        reason = "the halves go back to the caller, who still owns the socket through them"
    )]
    pub fn reunite(
        rx: TcpReadHalf<B>,
        tx: TcpWriteHalf,
    ) -> std::result::Result<Self, (TcpReadHalf<B>, TcpWriteHalf)> {
        match GlommioStream::unsplit(rx.stream, tx.stream) {
            Ok(stream) => Ok(Self { stream }),
            Err((rx, tx)) => Err((TcpReadHalf { stream: rx }, TcpWriteHalf { stream: tx })),
        }
    }
}

pin_project! {
    #[derive(Debug)]
    /// The reading half of a [`TcpStream`], from [`TcpStream::split`].
    ///
    /// Implements [`AsyncRead`], and [`AsyncBufRead`] when the stream was
    /// buffered. The read timeout and `peek` live here.
    ///
    /// [`AsyncRead`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncRead.html
    /// [`AsyncBufRead`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncBufRead.html
    pub struct TcpReadHalf<B: RxBuf = NonBuffered> {
        stream: GlommioStream<Rc<net::TcpStream>, B>
    }
}

pin_project! {
    #[derive(Debug)]
    /// The writing half of a [`TcpStream`], from [`TcpStream::split`].
    ///
    /// Implements [`AsyncWrite`]. The write timeout and `shutdown` live here.
    ///
    /// [`AsyncWrite`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncWrite.html
    pub struct TcpWriteHalf {
        stream: GlommioStream<Rc<net::TcpStream>, NonBuffered>
    }
}

impl<B: RxBuf> AsRawFd for TcpReadHalf<B> {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.stream().as_raw_fd()
    }
}

impl<B: RxBuf> AsFd for TcpReadHalf<B> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.stream().as_fd()
    }
}

impl AsRawFd for TcpWriteHalf {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.stream().as_raw_fd()
    }
}

impl AsFd for TcpWriteHalf {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.stream().as_fd()
    }
}

impl<B: RxBuf> TcpReadHalf<B> {
    /// Sets the read timeout, as [`TcpStream::set_read_timeout`] does.
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> Result<()> {
        self.stream.set_read_timeout(dur)
    }

    /// Returns the read timeout.
    pub fn read_timeout(&self) -> Option<Duration> {
        self.stream.read_timeout()
    }

    /// Receives data without removing it from the queue, as
    /// [`TcpStream::peek`] does.
    pub async fn peek(&self, buf: &mut [u8]) -> Result<usize> {
        self.stream.peek(buf).await.map_err(Into::into)
    }

    /// Polls for reading bytes directly into an uninitialized slice, as
    /// [`TcpStream::poll_read_uninit`] does.
    pub fn poll_read_uninit(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        self.stream.poll_read_uninit(cx, buf)
    }

    /// Reads bytes directly into an uninitialized slice, as
    /// [`TcpStream::read_uninit`] does. This is an inherent method (not part
    /// of [`AsyncRead`]).
    ///
    /// [`poll_read_uninit`](Self::poll_read_uninit) initializes every byte in
    /// the returned prefix before exposing it as `&mut [u8]` under the
    /// caller's exclusive borrow of `buf`.
    pub async fn read_uninit<'a>(
        &mut self,
        buf: &'a mut [MaybeUninit<u8>],
    ) -> io::Result<&'a mut [u8]> {
        self.stream.read_uninit(buf).await
    }

    /// Polls for reading bytes directly into `buf`'s spare capacity (reserving
    /// at least 64 bytes when full so `Poll::Ready(Ok(0))` unconditionally
    /// means end of stream), as [`TcpStream::poll_read_vec`] does. This is an
    /// inherent method (not part of [`AsyncRead`]).
    pub fn poll_read_vec(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut Vec<u8>,
    ) -> Poll<io::Result<usize>> {
        self.stream.poll_read_vec(cx, buf)
    }

    /// Reads bytes directly into `buf`'s spare capacity (reserving at least 64
    /// bytes when full so `Ok(0)` unconditionally means end of stream), as
    /// [`TcpStream::read_vec`] does. This is an inherent method (not part of
    /// [`AsyncRead`]).
    pub async fn read_vec(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        poll_fn(|cx| self.poll_read_vec(cx, buf)).await
    }

    /// Polls for reading bytes directly into `buf`'s next writable chunk, as
    /// [`TcpStream::poll_read_buf`] does. This is an inherent method (not part
    /// of [`AsyncRead`]).
    #[cfg(feature = "bytes")]
    pub fn poll_read_buf<T: bytes::BufMut + ?Sized>(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut T,
    ) -> Poll<io::Result<usize>> {
        self.stream.poll_read_buf(cx, buf)
    }

    /// Reads bytes directly into `buf`'s next writable chunk, as
    /// [`TcpStream::read_buf`] does. This is an inherent method (not part of
    /// [`AsyncRead`]).
    #[cfg(feature = "bytes")]
    pub async fn read_buf<T: bytes::BufMut + ?Sized>(&mut self, buf: &mut T) -> io::Result<usize> {
        poll_fn(|cx| self.poll_read_buf(cx, buf)).await
    }

    /// Returns the socket address of the remote peer.
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        self.stream.stream().peer_addr().map_err(Into::into)
    }

    /// Returns the socket address of the local half of this connection.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.stream.stream().local_addr().map_err(Into::into)
    }
}

impl TcpWriteHalf {
    /// Sets the write timeout, as [`TcpStream::set_write_timeout`] does.
    pub fn set_write_timeout(&self, dur: Option<Duration>) -> Result<()> {
        self.stream.set_write_timeout(dur)
    }

    /// Returns the write timeout.
    pub fn write_timeout(&self) -> Option<Duration> {
        self.stream.write_timeout()
    }

    /// Writes every slice in `bufs` in order, as
    /// [`TcpStream::write_all_vectored`] does.
    ///
    /// The contents of `bufs` are unspecified after this method returns. On
    /// error or cancellation, an unknown prefix of the bytes may have been
    /// written; this method is not cancel-safe.
    pub async fn write_all_vectored(&mut self, bufs: &mut [IoSlice<'_>]) -> io::Result<()> {
        self.stream.write_all_vectored(bufs).await
    }

    /// Shuts down the write direction, so the peer reads end of file.
    ///
    /// Only this direction: the read half's stream is not this half's to end.
    /// [`TcpStream::shutdown`] on the reunited stream takes a [`Shutdown`].
    pub async fn shutdown(&self) -> Result<()> {
        poll_fn(|cx| self.stream.poll_shutdown(cx, Shutdown::Write))
            .await
            .map_err(Into::into)
    }

    /// Sets `TCP_NODELAY`, as [`TcpStream::set_nodelay`] does.
    pub fn set_nodelay(&self, value: bool) -> Result<()> {
        self.stream.stream().set_nodelay(value).map_err(Into::into)
    }

    /// Returns whether `TCP_NODELAY` is set.
    pub fn nodelay(&self) -> Result<bool> {
        self.stream.stream().nodelay().map_err(Into::into)
    }

    /// Sets `IP_TTL` for packets this half sends, as [`TcpStream::set_ttl`]
    /// does.
    pub fn set_ttl(&self, ttl: u32) -> Result<()> {
        self.stream.stream().set_ttl(ttl).map_err(Into::into)
    }

    /// Returns `IP_TTL`.
    pub fn ttl(&self) -> Result<u32> {
        self.stream.stream().ttl().map_err(Into::into)
    }

    /// Enables or disables TCP keepalive probes, as
    /// [`TcpStream::set_keepalive`] does.
    ///
    /// # Examples
    ///
    /// ```
    /// use futures_lite::future::try_zip;
    /// use glommio::{
    ///     net::{TcpKeepalive, TcpListener, TcpStream},
    ///     LocalExecutor,
    /// };
    /// use std::time::Duration;
    ///
    /// LocalExecutor::default().run(async {
    ///     let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ///     let addr = listener.local_addr().unwrap();
    ///     let (_server, client) = try_zip(listener.accept(), TcpStream::connect(addr))
    ///         .await
    ///         .unwrap();
    ///     let (_rx, tx) = client.split();
    ///     let ka = TcpKeepalive::new()
    ///         .with_time(Duration::from_secs(60))
    ///         .with_interval(Duration::from_secs(10))
    ///         .with_retries(5);
    ///     tx.set_keepalive(Some(ka)).unwrap();
    ///     assert_eq!(tx.keepalive().unwrap(), Some(ka));
    ///     tx.set_keepalive(None).unwrap();
    ///     assert_eq!(tx.keepalive().unwrap(), None);
    /// });
    /// ```
    pub fn set_keepalive(&self, keepalive: Option<TcpKeepalive>) -> Result<()> {
        Ok(set_tcp_keepalive(self.stream.stream().as_fd(), keepalive)?)
    }

    /// Returns the active TCP keepalive configuration, or `None` if
    /// `SO_KEEPALIVE` is disabled.
    ///
    /// When `SO_KEEPALIVE` is enabled, all fields are populated from the
    /// kernel's current `TCP_KEEPIDLE`, `TCP_KEEPINTVL`, and `TCP_KEEPCNT`
    /// values (including OS defaults for any fields left unset, with
    /// sub-second durations truncated to whole seconds).
    ///
    /// # Examples
    ///
    /// ```
    /// use futures_lite::future::try_zip;
    /// use glommio::{
    ///     net::{TcpKeepalive, TcpListener, TcpStream},
    ///     LocalExecutor,
    /// };
    /// use std::time::Duration;
    ///
    /// LocalExecutor::default().run(async {
    ///     let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ///     let addr = listener.local_addr().unwrap();
    ///     let (_server, client) = try_zip(listener.accept(), TcpStream::connect(addr))
    ///         .await
    ///         .unwrap();
    ///     let (_rx, tx) = client.split();
    ///     assert_eq!(tx.keepalive().unwrap(), None);
    ///     let ka = TcpKeepalive::new()
    ///         .with_time(Duration::from_secs(30))
    ///         .with_interval(Duration::from_secs(5))
    ///         .with_retries(4);
    ///     tx.set_keepalive(Some(ka)).unwrap();
    ///     assert_eq!(tx.keepalive().unwrap(), Some(ka));
    /// });
    /// ```
    pub fn keepalive(&self) -> Result<Option<TcpKeepalive>> {
        Ok(get_tcp_keepalive(self.stream.stream().as_fd())?)
    }

    /// Returns the socket address of the remote peer.
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        self.stream.stream().peer_addr().map_err(Into::into)
    }

    /// Returns the socket address of the local half of this connection.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.stream.stream().local_addr().map_err(Into::into)
    }
}

impl<B: Buffered + Unpin> AsyncBufRead for TcpReadHalf<B> {
    fn poll_fill_buf<'a>(
        self: Pin<&'a mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<&'a [u8]>> {
        let this = self.project();
        this.stream.poll_fill_buf(cx)
    }

    fn consume(mut self: Pin<&mut Self>, amt: usize) {
        self.stream.consume(amt);
    }
}

impl<B: RxBuf + Unpin> AsyncRead for TcpReadHalf<B> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for TcpWriteHalf {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_close(cx)
    }
}

impl<B: Buffered + Unpin> AsyncBufRead for TcpStream<B> {
    fn poll_fill_buf<'a>(
        self: Pin<&'a mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<&'a [u8]>> {
        let this = self.project();
        this.stream.poll_fill_buf(cx)
    }

    fn consume(mut self: Pin<&mut Self>, amt: usize) {
        self.stream.consume(amt);
    }
}

impl<B: RxBuf + Unpin> AsyncRead for TcpStream<B> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<B: RxBuf + Unpin> AsyncWrite for TcpStream<B> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_close(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{channels::shared_channel, enclose, timer::Timer, LocalExecutorBuilder};
    use futures_lite::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
        StreamExt,
    };
    use rusty_fork::rusty_fork_test;
    use std::{
        cell::Cell,
        future::Future,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    };

    /// A kernel with buffer rings but no bundles answers the first bundled
    /// receive with EINVAL. The stream must re-arm the plain form, not
    /// unwrap the source it just gave up.
    #[test]
    fn a_bundled_einval_re_arms_plain() {
        use futures_lite::io::{AsyncReadExt, AsyncWriteExt};
        crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = super::TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut writer = super::TcpStream::connect(addr).await.unwrap();
                let mut reader = listener.accept().await.unwrap().buffered();
                reader
                    .stream
                    .end_multishot_with(std::io::Error::from_raw_os_error(libc::EINVAL), true);
                writer.write_all(b"hello").await.unwrap();
                let mut got = [0u8; 5];
                reader.read_exact(&mut got).await.unwrap();
                assert_eq!(&got, b"hello");
                assert!(
                    reader.stream.multishot_armed(),
                    "the plain form was not re-armed after the bundle was refused"
                );
            });
    }

    /// A real `ETIMEDOUT` can end a request the reactor has just throttled,
    /// before the throttle's cancellation lands. It is still the reader's:
    /// only the cancellation itself is the throttle's.
    #[test]
    fn a_real_timeout_ending_a_throttled_receive_reaches_the_reader() {
        crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let _writer = TcpStream::connect(addr).await.unwrap();
                let mut reader = listener.accept().await.unwrap().buffered();
                reader.stream.throttle_multishot();
                reader
                    .stream
                    .end_multishot_with(std::io::Error::from_raw_os_error(libc::ETIMEDOUT), false);
                let mut got = [0u8; 1];
                let read = futures_lite::future::poll_once(reader.read(&mut got)).await;
                let err = read
                    .expect("the timeout was swallowed as the throttle's and the read re-armed")
                    .unwrap_err();
                assert_eq!(err.raw_os_error(), Some(libc::ETIMEDOUT));
            });
    }

    /// The same holds for a peek waiting on the throttled request: a real
    /// `ETIMEDOUT` reaches it instead of being taken for the throttle's.
    #[test]
    fn a_real_timeout_ending_a_throttled_receive_reaches_a_peek() {
        crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let _writer = TcpStream::connect(addr).await.unwrap();
                let reader = listener.accept().await.unwrap().buffered();
                reader.stream.throttle_multishot();
                reader
                    .stream
                    .end_multishot_with(std::io::Error::from_raw_os_error(libc::ETIMEDOUT), false);
                let mut got = [0u8; 1];
                let peeked = futures_lite::future::poll_once(reader.peek(&mut got)).await;
                let err = peeked
                    .expect("the timeout was swallowed as the throttle's and the peek waited")
                    .unwrap_err();
                assert_eq!(err.raw_os_error(), Some(libc::ETIMEDOUT));
            });
    }

    /// The throttle's cancellation ends the request with `ECANCELED`, which
    /// the reader never sees: the request is re-armed and reads go on.
    #[test]
    fn the_throttles_cancellation_re_arms_the_receive() {
        use futures_lite::io::{AsyncReadExt, AsyncWriteExt};
        crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut writer = TcpStream::connect(addr).await.unwrap();
                let mut reader = listener.accept().await.unwrap().buffered();
                reader.stream.throttle_multishot();
                reader
                    .stream
                    .end_multishot_with(std::io::Error::from_raw_os_error(libc::ECANCELED), false);
                writer.write_all(b"hello").await.unwrap();
                let mut got = [0u8; 5];
                reader.read_exact(&mut got).await.unwrap();
                assert_eq!(&got, b"hello");
                assert!(
                    reader.stream.multishot_armed(),
                    "the receive was not re-armed after the throttle's cancellation"
                );
            });
    }

    /// The kernel ends a receive with a real `ETIMEDOUT` too, from a TCP
    /// user or keepalive timeout, and that is the reader's.
    #[test]
    fn a_real_timeout_ending_the_receive_reaches_the_reader() {
        crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let _writer = TcpStream::connect(addr).await.unwrap();
                let mut reader = listener.accept().await.unwrap().buffered();
                reader
                    .stream
                    .end_multishot_with(std::io::Error::from_raw_os_error(libc::ETIMEDOUT), false);
                let mut got = [0u8; 1];
                let read = futures_lite::future::poll_once(reader.read(&mut got)).await;
                let err = read
                    .expect("the timeout was swallowed and the read re-armed")
                    .unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
            });
    }

    /// A multishot receive the kernel ended with an error has already taken
    /// the socket's error, so the socket itself reads as a clean end of file
    /// afterwards. A peek has to report the receive's error, and leave it for
    /// the read, rather than look at the socket.
    #[test]
    fn a_peek_reports_the_error_that_ended_the_receive() {
        crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let writer = TcpStream::connect(addr).await.unwrap();
                let mut reader = listener.accept().await.unwrap().buffered();
                drop(writer);
                Timer::new(Duration::from_millis(20)).await;
                reader
                    .stream
                    .end_multishot_with(std::io::Error::from_raw_os_error(libc::ECONNRESET), false);

                let mut got = [0u8; 4];
                let peeked = reader.peek(&mut got).await;
                let err = std::io::Error::from(peeked.expect_err("the reset read as end of file"));
                assert_eq!(err.raw_os_error(), Some(libc::ECONNRESET));
                let err = reader
                    .read(&mut got)
                    .await
                    .expect_err("the peek took the reset away from the read");
                assert_eq!(err.raw_os_error(), Some(libc::ECONNRESET));
            });
    }

    /// Bytes already buffered come back from a peek even when the socket
    /// behind them has failed; the error waits for a later call.
    #[test]
    fn a_peek_returns_buffered_bytes_ahead_of_a_socket_error() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut writer = TcpStream::connect(addr).await.unwrap();
            let mut reader = listener.accept().await.unwrap().buffered();
            writer.write_all(b"abc").await.unwrap();
            let mut first = [0u8; 1];
            reader.read_exact(&mut first).await.unwrap();

            let linger = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            let set = unsafe {
                libc::setsockopt(
                    writer.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    &linger as *const _ as *const libc::c_void,
                    std::mem::size_of::<libc::linger>() as libc::socklen_t,
                )
            };
            assert_eq!(set, 0);
            drop(writer);
            Timer::new(Duration::from_millis(20)).await;

            let mut got = [0u8; 8];
            let peeked = reader
                .peek(&mut got)
                .await
                .expect("the reset hid the buffered bytes");
            assert_eq!(&got[..peeked], b"bc");

            let mut rest = [0u8; 2];
            reader.read_exact(&mut rest).await.unwrap();
            assert_eq!(&rest, b"bc");
            let err = reader
                .read(&mut got)
                .await
                .expect_err("the peek consumed the reset, so the read saw end of file");
            assert_eq!(err.raw_os_error(), Some(libc::ECONNRESET));
        });
    }

    /// A stream that ran out of kernel buffers reads on through the socket;
    /// when that read is the end of the stream, nothing is re-armed on it.
    #[test]
    fn end_of_file_after_running_dry_arms_nothing() {
        crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(1, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut hog_writer = TcpStream::connect(addr).await.unwrap();
                let _hog = listener.accept().await.unwrap().buffered();
                hog_writer.write_all(b"x").await.unwrap();
                Timer::new(Duration::from_millis(20)).await;

                let writer = TcpStream::connect(addr).await.unwrap();
                let mut reader = listener.accept().await.unwrap().buffered();
                drop(writer);
                Timer::new(Duration::from_millis(20)).await;
                let mut got = [0u8; 1];
                assert_eq!(reader.read(&mut got).await.unwrap(), 0);
                assert!(
                    !reader.stream.multishot_armed(),
                    "a receive was armed on a stream at its end"
                );
            });
    }

    #[test]
    fn a_read_timeout_of_duration_max_waits() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (client, server) = futures::join!(TcpStream::connect(addr), listener.accept());
            let (_client, mut server) = (client.unwrap(), server.unwrap());
            server.set_read_timeout(Some(Duration::MAX)).unwrap();
            let mut buf = [0u8; 8];
            let raced = futures::future::select(
                Box::pin(server.read(&mut buf)),
                Box::pin(crate::timer::sleep(Duration::from_millis(50))),
            )
            .await;
            assert!(matches!(raced, futures::future::Either::Right(_)));
        });
    }

    /// A connection already queued is accepted without the ring, and is
    /// closed on exec like one accepted through it.
    #[test]
    fn a_connection_accepted_without_the_ring_is_closed_on_exec() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let stream = listener.accept().await.unwrap();
            let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0, "F_GETFD failed on the accepted socket");
            assert_eq!(
                flags & libc::FD_CLOEXEC,
                libc::FD_CLOEXEC,
                "the accepted socket leaks across exec"
            );
        });
    }

    /// A receive buffer with no room cannot buffer anything: a fill reads
    /// nothing and is taken for the end of the stream, and a multishot
    /// arrival never fits. It is refused where it is made.
    #[test]
    #[should_panic(expected = "a stream's receive buffer needs room")]
    fn a_receive_buffer_needs_room() {
        let _ = Preallocated::new(0);
    }

    /// Guards against a failed `peer_addr` closing the descriptor the
    /// accepted stream still holds.
    #[test]
    fn a_failed_peer_addr_keeps_the_descriptor() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let accepted = listener.shared_accept().await.unwrap();
            socket2::SockRef::from(&client)
                .set_linger(Some(Duration::ZERO))
                .unwrap();
            drop(client);
            Timer::new(Duration::from_millis(20)).await;
            assert!(
                accepted.peer_addr().is_err(),
                "the reset peer still had an address"
            );
            let stream = accepted.bind_to_executor();
            assert_ne!(
                unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFD) },
                -1,
                "peer_addr closed the descriptor"
            );
        });
    }

    #[test]
    fn unresolvable_addresses_are_errors() {
        test_executor!(async move {
            assert!(TcpListener::bind("no port here").is_err());
            assert!(crate::net::UdpSocket::bind("no port here").is_err());
            let udp = crate::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            assert!(udp.send_to(b"x", "no port here").await.is_err());
            let empty: &[SocketAddr] = &[];
            assert!(TcpStream::connect(empty).await.is_err());
            assert!(TcpStream::connect_timeout(empty, Duration::from_secs(1))
                .await
                .is_err());
        });
    }

    #[test]
    fn tcp_listener_ttl() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_ttl(100).unwrap();
            assert_eq!(listener.ttl().unwrap(), 100);
        });
    }

    #[test]
    fn tcp_stream_ttl() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stream = TcpStream::connect(addr).await.unwrap();
            stream.set_ttl(100).unwrap();
            assert_eq!(stream.ttl().unwrap(), 100);
        });
    }

    #[test]
    fn tcp_stream_nodelay() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stream = TcpStream::connect(addr).await.unwrap();
            stream.set_nodelay(true).expect("set_nodelay call failed");
            assert!(stream.nodelay().unwrap());
        });
    }

    #[test]
    fn connect_local_server() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let coord = Rc::new(Cell::new(0));

            let listener_handle = crate::spawn_local(enclose! { (coord) async move {
                coord.set(1);
                let stream = listener.accept().await?;
                stream.peer_addr()
            }});

            while coord.get() != 1 {
                crate::executor().yield_task_queue_now().await;
            }
            let stream = TcpStream::connect(addr).await.unwrap();
            assert_eq!(listener_handle.await.unwrap(), stream.local_addr().unwrap());
        });
    }

    /// Nothing has been sent when the reader starts, so the read completes
    /// through the kernel rather than the speculative `recv`.
    #[test]
    fn a_buffered_read_completes_when_data_arrives_later() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let reader = crate::spawn_local(async move {
                let mut stream = listener.accept().await.unwrap().buffered();
                let mut buf = [0u8; 16];
                let read = stream.read(&mut buf).await.unwrap();
                buf[..read].to_vec()
            })
            .detach();

            let mut writer = TcpStream::connect(addr).await.unwrap();
            Timer::new(Duration::from_millis(50)).await;
            writer.write_all(b"late").await.unwrap();

            assert_eq!(reader.await.unwrap(), b"late".to_vec());
        });
    }

    /// The kernel still owns the buffer when the stream drops; repeated
    /// because a use-after-free here would be a race.
    #[test]
    fn dropping_a_stream_with_a_read_in_flight_is_safe() {
        test_executor!(async move {
            for _ in 0..50 {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();

                let reader = crate::spawn_local(async move {
                    let mut stream = listener.accept().await.unwrap().buffered();
                    let mut buf = [0u8; 16];
                    let _ = futures_lite::future::poll_once(stream.read(&mut buf)).await;
                })
                .detach();

                let mut writer = TcpStream::connect(addr).await.unwrap();
                reader.await.unwrap();
                let _ = writer.write_all(b"after the drop").await;
            }

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let echo = crate::spawn_local(async move {
                let mut stream = listener.accept().await.unwrap().buffered();
                let mut buf = [0u8; 8];
                let read = stream.read(&mut buf).await.unwrap();
                buf[..read].to_vec()
            })
            .detach();

            let mut writer = TcpStream::connect(addr).await.unwrap();
            writer.write_all(b"alive").await.unwrap();
            assert_eq!(echo.await.unwrap(), b"alive".to_vec());
        });
    }

    /// The futures-io default writes the first slice and returns, so without a
    /// `poll_write_vectored` of our own a caller pays a syscall per buffer.
    #[test]
    fn write_vectored_writes_every_slice() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let server = crate::spawn_local(async move {
                let mut stream = listener.accept().await.unwrap();
                let mut received = Vec::new();
                let mut buf = [0u8; 64];
                loop {
                    let read = stream.read(&mut buf).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    received.extend_from_slice(&buf[..read]);
                }
                received
            })
            .detach();

            let status = &b"HTTP/1.1 200 OK\r\n"[..];
            let headers = &b"content-length: 2\r\n\r\n"[..];
            let body = &b"hi"[..];
            let whole: Vec<u8> = [status, headers, body].concat();

            let mut client = TcpStream::connect(addr).await.unwrap();
            let written = client
                .write_vectored(&[
                    IoSlice::new(status),
                    IoSlice::new(headers),
                    IoSlice::new(body),
                ])
                .await
                .unwrap();

            assert_eq!(
                written,
                whole.len(),
                "one vectored write should have taken every slice, not just the first"
            );

            client.close().await.unwrap();
            assert_eq!(server.await.unwrap(), whole);
        });
    }

    #[test]
    fn multi_executor_bind_works() {
        test_executor!(async move {
            let addr_getter = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = addr_getter.local_addr().unwrap();
            let (first_sender, first_receiver) = shared_channel::new_bounded(1);
            let (second_sender, second_receiver) = shared_channel::new_bounded(1);

            let ex1 = LocalExecutorBuilder::default()
                .spawn(move || async move {
                    let receiver = first_receiver.connect().await;
                    let _ = TcpListener::bind(addr).unwrap();
                    receiver.recv().await.unwrap();
                })
                .unwrap();

            let ex2 = LocalExecutorBuilder::default()
                .spawn(move || async move {
                    let receiver = second_receiver.connect().await;
                    let _ = TcpListener::bind(addr).unwrap();
                    receiver.recv().await.unwrap();
                })
                .unwrap();

            Timer::new(Duration::from_millis(100)).await;

            let sender = first_sender.connect().await;
            sender.try_send(0).unwrap();
            let sender = second_sender.connect().await;
            sender.try_send(0).unwrap();

            ex1.join().unwrap();
            ex2.join().unwrap();
        });
    }

    #[test]
    fn multi_executor_accept() {
        let (sender, receiver) = shared_channel::new_bounded(1);
        let (addr_sender, addr_receiver) = shared_channel::new_bounded(1);
        let connected = Arc::new(AtomicUsize::new(0));

        let status = connected.clone();
        let ex1 = LocalExecutorBuilder::default()
            .spawn(move || async move {
                let sender = sender.connect().await;
                let addr_sender = addr_sender.connect().await;
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                addr_sender.try_send(addr).unwrap();

                status.store(1, Ordering::Relaxed);
                let accepted = listener.shared_accept().await.unwrap();
                sender.try_send(accepted).unwrap();
            })
            .unwrap();

        let status = connected.clone();
        let ex2 = LocalExecutorBuilder::default()
            .spawn(move || async move {
                let receiver = receiver.connect().await;
                let accepted = receiver.recv().await.unwrap();
                let _ = accepted.bind_to_executor();
                status.store(2, Ordering::Relaxed);
            })
            .unwrap();

        let ex3 = LocalExecutorBuilder::default()
            .spawn(move || async move {
                let receiver = addr_receiver.connect().await;
                let addr = receiver.recv().await.unwrap();
                TcpStream::connect(addr).await.unwrap();
            })
            .unwrap();

        ex1.join().unwrap();
        ex2.join().unwrap();
        ex3.join().unwrap();
        assert_eq!(connected.load(Ordering::Relaxed), 2);
    }

    /// Once the listener is dropped its port must refuse connections. A
    /// process another test spawns holds a copy of every descriptor until
    /// it execs, which can keep the listening socket open for a moment
    /// after the drop, so an attempt that still reaches it (accepted, reset,
    /// or timed out on a full backlog) is retried until the refusal arrives.
    #[test]
    fn stream_of_connections() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let coord = Rc::new(Cell::new(0));

            let listener_handle = crate::spawn_local(enclose! { (coord) async move {
                coord.set(1);
                listener.incoming().take(4).try_for_each(|addr| {
                    addr.map(|_| ())
                }).await
            }});

            while coord.get() != 1 {
                crate::executor().yield_task_queue_now().await;
            }
            let mut handles = Vec::with_capacity(4);
            for _ in 0..4 {
                handles.push(
                    crate::spawn_local(async move { TcpStream::connect(addr).await }).detach(),
                );
            }

            for handle in handles.drain(..) {
                handle.await.unwrap().unwrap();
            }
            listener_handle.await.unwrap();

            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let attempt = TcpStream::connect_timeout(addr, Duration::from_secs(1)).await;
                match attempt.map_err(io::Error::from) {
                    Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => break,
                    Ok(_) => {}
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::TimedOut
                        ) => {}
                    Err(err) => panic!("expected a refusal, got {err}"),
                }
                assert!(
                    Instant::now() < deadline,
                    "server is now dead, connection must fail"
                );
                Timer::new(Duration::from_millis(1)).await;
            }
        });
    }

    /// The timer gives the spawned tasks time to be sent down to the ring,
    /// after which we can establish 128 connections and all of that would
    /// accept.
    #[test]
    fn parallel_accept() {
        test_executor!(async move {
            let listener = Rc::new(TcpListener::bind("127.0.0.1:0").unwrap());
            let addr = listener.local_addr().unwrap();

            let mut handles = Vec::new();

            for _ in 0..128 {
                handles.push(
                    crate::spawn_local(enclose! { (listener) async move {
                        let _accept = listener.accept().await.unwrap();
                    }})
                    .detach(),
                );
            }
            Timer::new(Duration::from_millis(100)).await;

            for _ in 0..128 {
                handles.push(
                    crate::spawn_local(async move {
                        let _stream = TcpStream::connect(addr).await.unwrap();
                    })
                    .detach(),
                );
            }

            for handle in handles {
                handle.await.unwrap();
            }
        });
    }

    #[test]
    fn connect_and_ping_pong() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let coord = Rc::new(Cell::new(0));

            let listener_handle = crate::spawn_local(enclose! { (coord) async move {
                coord.set(1);
                let mut stream = listener.accept().await?;
                let mut byte = [0u8; 1];
                let read = stream.read(&mut byte).await?;
                assert_eq!(read, 1);
                io::Result::Ok(byte[0])
            }})
            .detach();

            while coord.get() != 1 {
                crate::executor().yield_task_queue_now().await;
            }
            let mut stream = TcpStream::connect(addr).await.unwrap();

            let byte = [65u8; 1];
            let b = stream.write(&byte).await.unwrap();
            assert_eq!(b, 1);
            assert_eq!(listener_handle.await.unwrap().unwrap(), 65u8);
        });
    }

    #[test]
    fn test_read_until() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let listener_handle = crate::spawn_local(async move {
                let mut stream = listener.accept().await?.buffered();
                let mut buf = Vec::new();
                stream.read_until(10, &mut buf).await?;
                io::Result::Ok(buf.len())
            })
            .detach();

            let mut stream = TcpStream::connect(addr).await.unwrap();

            let vec = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
            let b = stream.write(&vec).await.unwrap();
            assert_eq!(b, 10);
            assert_eq!(listener_handle.await.unwrap().unwrap(), 10);
        });
    }

    #[test]
    fn test_read_line() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let listener_handle = crate::spawn_local(async move {
                let mut stream = listener.accept().await?.buffered();
                let mut buf = String::new();
                stream.read_line(&mut buf).await?;
                io::Result::Ok(buf.len())
            })
            .detach();

            let mut stream = TcpStream::connect(addr).await.unwrap();

            let b = stream.write(b"line\n").await.unwrap();
            assert_eq!(b, 5);
            assert_eq!(listener_handle.await.unwrap().unwrap(), 5);
        });
    }

    #[test]
    fn test_lines() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let listener_handle = crate::spawn_local(async move {
                let stream = listener.accept().await?.buffered();
                io::Result::Ok(stream.lines().count().await)
            })
            .detach();

            let mut stream = TcpStream::connect(addr).await.unwrap();

            stream.write(b"line1\nline2\nline3\n").await.unwrap();
            stream.write(b"line4\nline5\nline6\n").await.unwrap();
            stream.close().await.unwrap();
            assert_eq!(listener_handle.await.unwrap().unwrap(), 6);
        });
    }

    #[test]
    fn multibuf_fill() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let listener_handle = crate::spawn_local(async move {
                let mut stream = listener.accept().await?.buffered();
                let buf = stream.fill_buf().await?;
                assert_eq!(
                    &buf[0..4],
                    b"msg1",
                    "likely both messages were coalesced together"
                );
                stream.consume(4);
                let buf = stream.fill_buf().await?;
                assert_eq!(buf, b"msg2");
                stream.consume(4);
                let buf = stream.fill_buf().await?;
                assert_eq!(buf.len(), 0);
                io::Result::Ok(())
            })
            .detach();

            let mut stream = TcpStream::connect(addr).await.unwrap();

            let b = stream.write(b"msg1").await.unwrap();
            assert_eq!(b, 4);
            stream.write(b"msg2").await.unwrap();
            assert_eq!(b, 4);
            stream.close().await.unwrap();
            listener_handle.await.unwrap().unwrap();
        });
    }

    #[test]
    fn overconsume() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let listener_handle = crate::spawn_local(async move {
                let mut stream = listener.accept().await?.buffered();
                let buf = stream.fill_buf().await?;
                assert_eq!(buf.len(), 4);
                stream.consume(100);
                let buf = stream.fill_buf().await?;
                assert_eq!(buf.len(), 0);
                io::Result::Ok(())
            })
            .detach();

            let mut stream = TcpStream::connect(addr).await.unwrap();

            stream.write(b"msg1").await.unwrap();
            stream.close().await.unwrap();
            listener_handle.await.unwrap().unwrap();
        });
    }

    #[test]
    fn repeated_fill_before_consume() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let listener_handle = crate::spawn_local(async move {
                let mut stream = listener.accept().await?.buffered();
                let buf = stream.fill_buf().await?;
                assert_eq!(buf, b"msg1");
                let buf = stream.fill_buf().await?;
                assert_eq!(buf, b"msg1");
                stream.consume(4);
                let buf = stream.fill_buf().await?;
                assert!(buf.is_empty());
                io::Result::Ok(())
            })
            .detach();

            let mut stream = TcpStream::connect(addr).await.unwrap();

            stream.write(b"msg1").await.unwrap();
            stream.close().await.unwrap();
            listener_handle.await.unwrap().unwrap();
        });
    }

    #[test]
    fn peek() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let listener_handle = crate::spawn_local(async move {
                let mut stream = listener.accept().await?;
                let mut buf = [0u8; 64];
                for _ in 0..10 {
                    let b = stream.peek(&mut buf).await?;
                    assert_eq!(b, 4);
                    assert_eq!(&buf[0..4], b"msg1");
                }
                stream.read(&mut buf).await?;
                stream.peek(&mut buf).await
            })
            .detach();

            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream.write(b"msg1").await.unwrap();
            stream.close().await.unwrap();
            let res = listener_handle.await.unwrap().unwrap();
            assert_eq!(res, 0);
        });
    }

    #[test]
    fn tcp_connect_timeout() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            match TcpStream::connect_timeout(addr, Duration::from_millis(250)).await {
                Ok(_) => {}
                Err(e) => panic!("unexpected error {}", e),
            }
        });
    }

    /// A saturated loopback listener drops incoming SYNs without replying, so
    /// `connect_timeout` deterministically fails with `TimedOut` without
    /// emitting any off-machine packets.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_timeout_error() {
        test_executor!(async move {
            let blackhole = LoopbackBlackhole::new();
            match TcpStream::connect_timeout(blackhole.addr(), Duration::from_millis(250)).await {
                Ok(_) => panic!("unexpected success"),
                Err(GlommioError::IoError(ref e)) if e.kind() == io::ErrorKind::TimedOut => {}
                Err(e) => panic!("unexpected error {}", e),
            }
        });
    }

    #[test]
    fn tcp_read_timeout() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let ltask = crate::spawn_local(async move {
                let mut stream = listener.accept().await?;
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut buf = [0u8; 64];
                let now = Instant::now();
                match stream.read(&mut buf).await {
                    Ok(_) => unreachable!(),
                    Err(x) => {
                        assert_eq!(x.kind(), io::ErrorKind::TimedOut);
                    }
                };
                assert!(now.elapsed().as_secs() >= 1);
                io::Result::Ok(0)
            });

            let _s = TcpStream::connect(addr).await.unwrap();
            ltask.await.unwrap();
        });
    }

    /// A buffered read times out too, though it waits on a completion.
    #[test]
    fn tcp_buffered_read_timeout() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let ltask = crate::spawn_local(async move {
                let mut stream = listener.accept().await?.buffered();
                stream
                    .set_read_timeout(Some(Duration::from_millis(100)))
                    .unwrap();
                let mut buf = [0u8; 64];
                let now = Instant::now();
                let read = crate::timer::timeout(Duration::from_secs(5), async {
                    Ok(stream.read(&mut buf).await)
                })
                .await
                .expect("the read timeout never fired");
                assert_eq!(read.unwrap_err().kind(), io::ErrorKind::TimedOut);
                assert!(now.elapsed() < Duration::from_secs(2));
                io::Result::Ok(0)
            });

            let _s = TcpStream::connect(addr).await.unwrap();
            ltask.await.unwrap();
        });
    }

    /// Data sent after a buffered read timed out is delivered by the next read.
    #[test]
    fn tcp_buffered_read_after_timeout_gets_late_data() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = crate::channels::local_channel::new_bounded(1);

            let ltask = crate::spawn_local(async move {
                let mut stream = listener.accept().await?.buffered();
                stream
                    .set_read_timeout(Some(Duration::from_millis(100)))
                    .unwrap();
                let mut buf = [0u8; 64];
                let err = stream.read(&mut buf).await.unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::TimedOut);
                tx.send(()).await.unwrap();
                let n = stream.read(&mut buf).await?;
                assert_eq!(&buf[..n], b"late");
                io::Result::Ok(0)
            });

            let mut client = TcpStream::connect(addr).await.unwrap();
            rx.recv().await.unwrap();
            client.write_all(b"late").await.unwrap();
            ltask.await.unwrap();
        });
    }

    /// Tries to overflow the amount of wakers possible.
    #[test]
    fn tcp_force_poll() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let ltask = crate::spawn_local(async move {
                let mut stream = listener.accept().await?;
                poll_fn(|cx| {
                    let mut buf = [0u8; 64];
                    for _ in 0..64_000 {
                        if Pin::new(&mut stream).poll_read(cx, &mut buf).is_ready() {
                            panic!("should be pending");
                        }
                    }
                    Poll::Ready(())
                })
                .await;
                io::Result::Ok(0)
            });

            let _s = TcpStream::connect(addr).await.unwrap();
            ltask.await.unwrap();
        });
    }

    #[test]
    fn tcp_invalid_timeout() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let ltask = crate::spawn_local(async move {
                let stream = listener.accept().await?;
                stream
                    .set_write_timeout(Some(Duration::from_nanos(0)))
                    .unwrap_err();
                assert!(stream.write_timeout().is_none());
                stream
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                assert_eq!(stream.write_timeout(), Some(Duration::from_secs(1)));
                io::Result::Ok(0)
            });

            let _s = TcpStream::connect(addr).await.unwrap();
            ltask.await.unwrap();
        });
    }

    #[test]
    fn accepted_tcp_stream_peer_addr() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let peer_addr = crate::spawn_local(async move {
                let accepted = listener.shared_accept().await.unwrap();
                let peer_addr = accepted.peer_addr().unwrap();
                let stream = accepted.bind_to_executor();
                assert_eq!(peer_addr, stream.peer_addr().unwrap());
                peer_addr
            });

            let s = TcpStream::connect(addr).await.unwrap();
            assert_eq!(s.local_addr().unwrap(), peer_addr.await);
        });
    }

    #[test]
    fn tcp_stream_into_raw_fd() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let stream = TcpStream::connect(addr).await.unwrap();
            let original_fd = stream.as_raw_fd();

            let raw_fd = stream.into_raw_fd();
            assert_eq!(original_fd, raw_fd);

            let restored_stream = unsafe { TcpStream::from_raw_fd(raw_fd) };
            assert_eq!(restored_stream.as_raw_fd(), raw_fd);

            std::mem::drop(restored_stream);
        });
    }

    /// Sets timeouts to verify they get cleaned up; creates a new stream and
    /// verifies timeouts are reset.
    #[test]
    fn tcp_stream_into_raw_fd_with_timeouts() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let stream = TcpStream::connect(addr).await.unwrap();

            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(30)))
                .unwrap();

            assert_eq!(stream.read_timeout(), Some(Duration::from_secs(30)));
            assert_eq!(stream.write_timeout(), Some(Duration::from_secs(30)));

            let original_fd = stream.as_raw_fd();

            let raw_fd = stream.into_raw_fd();
            assert_eq!(original_fd, raw_fd);

            let restored_stream = unsafe { TcpStream::from_raw_fd(raw_fd) };
            assert_eq!(restored_stream.read_timeout(), None);
            assert_eq!(restored_stream.write_timeout(), None);

            std::mem::drop(restored_stream);
        });
    }

    /// A connection is accepted and used on one executor, converted back to
    /// an `AcceptedTcpStream` with `into_accepted()`, migrated to a second
    /// executor, and resumed there - all on the same underlying fd.
    ///
    /// ex1: accept, do the first exchange, then hand the live connection off.
    /// ex2: bind the migrated connection and resume the same TCP session.
    /// ex3: client driving both stages over a single connection.
    #[test]
    fn tcp_stream_into_accepted_round_trip() {
        let (stream_sender, stream_receiver) = shared_channel::new_bounded(1);
        let (addr_sender, addr_receiver) = shared_channel::new_bounded(1);

        let ex1 = LocalExecutorBuilder::default()
            .spawn(move || async move {
                let stream_sender = stream_sender.connect().await;
                let addr_sender = addr_sender.connect().await;
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                addr_sender
                    .try_send(listener.local_addr().unwrap())
                    .unwrap();

                let mut stream = listener.accept().await.unwrap();
                let mut buf = [0u8; 4];
                stream.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"ping");
                stream.write_all(b"pong").await.unwrap();

                stream_sender.try_send(stream.into_accepted()).unwrap();
            })
            .unwrap();

        let ex2 = LocalExecutorBuilder::default()
            .spawn(move || async move {
                let stream_receiver = stream_receiver.connect().await;
                let accepted = stream_receiver.recv().await.unwrap();
                let mut stream = accepted.bind_to_executor();

                let mut buf = [0u8; 5];
                stream.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"hello");
                stream.write_all(b"world").await.unwrap();
            })
            .unwrap();

        let ex3 = LocalExecutorBuilder::default()
            .spawn(move || async move {
                let addr_receiver = addr_receiver.connect().await;
                let addr = addr_receiver.recv().await.unwrap();
                let mut client = TcpStream::connect(addr).await.unwrap();

                client.write_all(b"ping").await.unwrap();
                let mut buf = [0u8; 4];
                client.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"pong");

                client.write_all(b"hello").await.unwrap();
                let mut buf = [0u8; 5];
                client.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"world");
            })
            .unwrap();

        ex1.join().unwrap();
        ex2.join().unwrap();
        ex3.join().unwrap();
    }

    /// Blocks in `poll(2)` until `fd` is readable, which waits for data to
    /// arrive without giving the reactor a pass.
    fn wait_readable(fd: RawFd) {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pollfd, 1, 5000) };
        assert_eq!(ready, 1, "no data arrived within five seconds");
    }

    /// Data the peer sent before the first read is there to take at once.
    /// A stream that armed a readiness poll when it was built waited for the
    /// reactor to complete that poll instead, a full pass later.
    #[test]
    fn a_new_stream_reads_waiting_data_on_its_first_poll() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap();

            client.write_all(b"ping").await.unwrap();
            wait_readable(server.as_raw_fd());
            let mut buf = [0u8; 4];
            let read = futures_lite::future::poll_once(server.read(&mut buf)).await;
            assert_eq!(
                read.expect("the accepted stream waited for a reactor pass")
                    .unwrap(),
                4
            );

            server.write_all(b"pong").await.unwrap();
            wait_readable(client.as_raw_fd());
            let read = futures_lite::future::poll_once(client.read(&mut buf)).await;
            assert_eq!(
                read.expect("the connected stream waited for a reactor pass")
                    .unwrap(),
                4
            );
        });
    }

    /// A buffered stream hands a read at least as large as its buffer
    /// straight to the socket, which must not wait on a poll armed at
    /// construction either.
    #[test]
    fn a_new_buffered_stream_reads_large_on_its_first_poll() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap().buffered();
            assert!(!server.multishot_armed());

            client.write_all(b"ping").await.unwrap();
            wait_readable(server.as_raw_fd());
            let mut buf = vec![0u8; Preallocated::DEFAULT_BUFFER_SIZE];
            let read = futures_lite::future::poll_once(server.read(&mut buf)).await;
            assert_eq!(
                read.expect("the buffered stream waited for a reactor pass")
                    .unwrap(),
                4
            );
        });
    }

    /// Shrinks both ends' socket buffers and writes until `poll_write`
    /// suspends and arms the write timeout.
    async fn arm_write_timeout<W: AsyncWrite + Unpin + AsFd>(writer: &mut W, peer: &impl AsFd) {
        socket2::SockRef::from(&*writer)
            .set_send_buffer_size(4096)
            .unwrap();
        socket2::SockRef::from(peer)
            .set_recv_buffer_size(4096)
            .unwrap();
        let chunk = vec![0x55u8; 64 * 1024];
        for _ in 0..1024 {
            if futures_lite::future::poll_once(writer.write(&chunk))
                .await
                .is_none()
            {
                return;
            }
        }
        panic!("write never returned Pending to arm write_timeout");
    }

    /// Dropping a stream with armed read and write timeouts withdraws both
    /// timers from the reactor immediately rather than leaving them behind
    /// until expiry.
    #[test]
    fn dropping_stream_cancels_armed_timeouts() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let peer = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap();
            server
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            server
                .set_write_timeout(Some(Duration::from_secs(30)))
                .unwrap();

            let mut buf = [0u8; 8];
            assert!(futures_lite::future::poll_once(server.read(&mut buf))
                .await
                .is_none());
            arm_write_timeout(&mut server, &peer).await;

            let reactor = crate::executor().reactor();
            let read_id = server
                .stream
                .read_timeout_handle()
                .expect("read timeout should be armed");
            let write_id = server
                .stream
                .write_timeout_handle()
                .expect("write timeout should be armed");
            assert!(reactor.timer_exists(read_id));
            assert!(reactor.timer_exists(write_id));

            drop(server);

            assert!(
                !reactor.timer_exists(read_id),
                "dropping stream leaked armed read timeout timer"
            );
            assert!(
                !reactor.timer_exists(write_id),
                "dropping stream leaked armed write timeout timer"
            );
        });
    }

    /// Dropping a split read or write half cancels only that half's armed
    /// timeout timer.
    #[test]
    fn dropping_split_halves_cancels_armed_timeouts() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let peer = TcpStream::connect(addr).await.unwrap();
            let server = listener.accept().await.unwrap();
            let (mut rx, mut tx) = server.split();

            rx.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            tx.set_write_timeout(Some(Duration::from_secs(30))).unwrap();

            let mut buf = [0u8; 8];
            assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                .await
                .is_none());
            arm_write_timeout(&mut tx, &peer).await;

            let reactor = crate::executor().reactor();
            let read_id = rx
                .stream
                .read_timeout_handle()
                .expect("read timeout should be armed");
            let write_id = tx
                .stream
                .write_timeout_handle()
                .expect("write timeout should be armed");
            assert!(reactor.timer_exists(read_id));
            assert!(reactor.timer_exists(write_id));

            drop(rx);
            assert!(
                !reactor.timer_exists(read_id),
                "dropping read half leaked armed read timeout timer"
            );
            assert!(
                reactor.timer_exists(write_id),
                "dropping read half cancelled unrelated write timeout timer"
            );

            drop(tx);
            assert!(
                !reactor.timer_exists(write_id),
                "dropping write half leaked armed write timeout timer"
            );
        });
    }

    /// Closing the write half via `AsyncWriteExt::close` cancels any armed
    /// write timeout even while the stream stays alive.
    #[test]
    fn poll_close_cancels_armed_write_timeout() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let peer = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap();
            server
                .set_write_timeout(Some(Duration::from_secs(30)))
                .unwrap();

            arm_write_timeout(&mut server, &peer).await;

            let reactor = crate::executor().reactor();
            let write_id = server
                .stream
                .write_timeout_handle()
                .expect("write timeout should be armed");
            assert!(reactor.timer_exists(write_id));

            server.close().await.unwrap();

            assert!(
                !reactor.timer_exists(write_id),
                "poll_close leaked armed write timeout timer"
            );
            assert!(server.stream.write_timeout_handle().is_none());
        });
    }

    /// Clearing or changing a stream timeout cancels any previously armed
    /// timer from an abandoned operation so later reads honor the new setting.
    #[test]
    fn changing_or_clearing_timeout_cancels_armed_timer() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let _peer = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap();
            server
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();

            let mut buf = [0u8; 8];
            assert!(futures_lite::future::poll_once(server.read(&mut buf))
                .await
                .is_none());

            let reactor = crate::executor().reactor();
            let old_id = server
                .stream
                .read_timeout_handle()
                .expect("read timeout should be armed");
            assert!(reactor.timer_exists(old_id));

            server.set_read_timeout(None).unwrap();
            assert!(!reactor.timer_exists(old_id));

            server
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            assert!(futures_lite::future::poll_once(server.read(&mut buf))
                .await
                .is_none());
            server
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();

            let res = crate::timer::timeout(Duration::from_secs(1), async {
                Ok(server.read(&mut buf).await)
            })
            .await
            .expect("shortened read timeout did not replace previous 30s timer");
            assert_eq!(res.unwrap_err().kind(), io::ErrorKind::TimedOut);
        });
    }

    /// If a stream with an already-armed timeout is subsequently polled from a
    /// different task, the timer's waker is updated so that the new task is
    /// woken when the deadline expires.
    #[test]
    fn armed_timeout_updates_waker_when_polled_from_new_task() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let _peer = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap();
            server
                .set_read_timeout(Some(Duration::from_millis(30)))
                .unwrap();

            let mut buf = [0u8; 8];
            let noop = futures_lite::future::poll_fn(|_| {
                let waker = std::task::Waker::noop();
                let mut cx = Context::from_waker(waker);
                assert!(Pin::new(&mut server)
                    .poll_read(&mut cx, &mut buf)
                    .is_pending());
                Poll::Ready(())
            });
            noop.await;

            let reader = crate::spawn_local(async move {
                let mut buf = [0u8; 8];
                server.read(&mut buf).await
            });

            let res = crate::timer::timeout(Duration::from_secs(1), async { Ok(reader.await) })
                .await
                .expect("new task was never woken when armed read timeout expired");
            assert_eq!(res.unwrap_err().kind(), io::ErrorKind::TimedOut);
        });
    }

    /// A speculative buffered fill after a cancelled timed read clears the
    /// armed read timeout so later reads do not time out on the old deadline.
    #[test]
    fn speculative_buffered_fill_cancels_armed_read_timeout() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut peer = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap().buffered();
            server
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();

            let mut big = vec![0u8; Preallocated::DEFAULT_BUFFER_SIZE];
            assert!(futures_lite::future::poll_once(server.read(&mut big))
                .await
                .is_none());

            let reactor = crate::executor().reactor();
            let read_id = server
                .stream
                .read_timeout_handle()
                .expect("read timeout should be armed");
            assert!(reactor.timer_exists(read_id));

            peer.write_all(b"hi").await.unwrap();
            wait_readable(server.as_raw_fd());

            let mut small = [0u8; 2];
            assert_eq!(server.read(&mut small).await.unwrap(), 2);
            assert_eq!(&small, b"hi");
            assert!(
                !reactor.timer_exists(read_id),
                "speculative buffered fill leaked armed read timeout timer"
            );
        });
    }

    rusty_fork_test! {
        /// Cancelling `TcpListener::accept` must cancel its in-flight `ACCEPT`
        /// request instead of caching it on the listener and silently accepting
        /// subsequent connections into limbo.
        #[test]
        fn cancelled_tcp_accept_does_not_cache_source_or_accept_client() {
            test_executor!(async move {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();

                let timed_out = crate::timer::timeout(Duration::from_millis(20), async {
                    listener.accept().await
                })
                .await;
                assert!(timed_out.is_err());
                assert!(
                    listener.current_source.borrow().is_none(),
                    "cancelled accept left a cached Source on TcpListener"
                );

                Timer::new(Duration::from_millis(20)).await;
                let before = std::fs::read_dir("/proc/self/fd").unwrap().count();
                let mut client = std::net::TcpStream::connect(addr).unwrap();
                Timer::new(Duration::from_millis(30)).await;
                let after = std::fs::read_dir("/proc/self/fd").unwrap().count();
                assert_eq!(
                    after,
                    before + 1,
                    "cancelled accept kept an ACCEPT active and accepted a socket in limbo"
                );

                let mut server = listener.accept().await.unwrap();
                std::io::Write::write_all(&mut client, b"ok").unwrap();
                let mut buf = [0u8; 2];
                server.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"ok");
            });
        }
    }

    /// Dropping an `accept` future after the kernel already completed the
    /// `ACCEPT` closes the orphaned socket promptly instead of stranding it on
    /// the listener.
    #[test]
    fn cancelled_tcp_accept_closes_raced_connection() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let mut accept_fut = Box::pin(listener.accept());
            let first = futures_lite::future::poll_once(&mut accept_fut).await;
            assert!(first.is_none());
            Timer::new(Duration::from_millis(10)).await;

            let peer = std::thread::spawn(move || {
                let mut client = std::net::TcpStream::connect(addr).unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut b = [0u8; 1];
                std::io::Read::read(&mut client, &mut b).map_err(|e| e.kind())
            });

            Timer::new(Duration::from_millis(30)).await;
            drop(accept_fut);
            Timer::new(Duration::from_millis(20)).await;

            let res = peer.join().unwrap();
            assert_eq!(
                res,
                Ok(0),
                "orphaned accepted connection stayed open instead of closing on future drop"
            );
        });
    }

    /// Design guard: cancelling one concurrent `accept` on a shared
    /// `TcpListener` does not interfere with a sibling `accept` waiting for a
    /// connection.
    #[test]
    fn concurrent_tcp_accepts_survive_sibling_cancellation() {
        test_executor!(async move {
            let listener = Rc::new(TcpListener::bind("127.0.0.1:0").unwrap());
            let addr = listener.local_addr().unwrap();

            let l1 = listener.clone();
            let cancelled = crate::spawn_local(async move {
                let _ =
                    crate::timer::timeout(Duration::from_millis(20), async { l1.accept().await })
                        .await;
            });

            let l2 = listener.clone();
            let survivor = crate::spawn_local(async move {
                let mut stream = l2.accept().await.unwrap();
                let mut buf = [0u8; 2];
                stream.read_exact(&mut buf).await.unwrap();
                buf
            });

            cancelled.await;
            Timer::new(Duration::from_millis(20)).await;
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(b"hi").await.unwrap();

            let got = crate::timer::timeout(Duration::from_secs(1), async { Ok(survivor.await) })
                .await
                .expect("surviving accept did not receive the connection");
            assert_eq!(&got, b"hi");
        });
    }

    /// Repeated polls of `poll_shared_accept` from the same task deduplicate
    /// its waker instead of pushing one entry per poll onto `current_source`.
    #[test]
    fn poll_shared_accept_does_not_accumulate_wakers() {
        struct CountingWaker {
            inner: std::task::Waker,
            count: Arc<AtomicUsize>,
        }

        impl std::task::Wake for CountingWaker {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.count.fetch_add(1, Ordering::SeqCst);
                self.inner.wake_by_ref();
            }
        }

        test_executor!(async move {
            let listener = Rc::new(TcpListener::bind("127.0.0.1:0").unwrap());
            let addr = listener.local_addr().unwrap();
            let count = Arc::new(AtomicUsize::new(0));

            let l = listener.clone();
            let wake_count = count.clone();
            let task = crate::spawn_local(async move {
                let mut polled = false;
                poll_fn(|cx| {
                    let waker = std::task::Waker::from(Arc::new(CountingWaker {
                        inner: cx.waker().clone(),
                        count: wake_count.clone(),
                    }));
                    let mut cx = Context::from_waker(&waker);
                    if !polled {
                        polled = true;
                        for _ in 0..500 {
                            assert!(l.poll_shared_accept(&mut cx).is_pending());
                        }
                        return Poll::Pending;
                    }
                    l.poll_shared_accept(&mut cx)
                })
                .await
                .unwrap()
                .bind_to_executor()
            });

            Timer::new(Duration::from_millis(10)).await;
            let _client = TcpStream::connect(addr).await.unwrap();
            let _server = task.await;

            let wakes = count.load(Ordering::SeqCst);
            assert!(
                wakes <= 1,
                "poll_shared_accept accumulated duplicate wakers: one accept triggered {wakes} wakes"
            );
        });
    }

    /// Two tasks concurrently polling `poll_shared_accept` on one listener
    /// both stay registered and each receives one of two incoming connections.
    #[test]
    fn two_tasks_polling_poll_shared_accept_both_accept() {
        test_executor!(async move {
            let listener = Rc::new(TcpListener::bind("127.0.0.1:0").unwrap());
            let addr = listener.local_addr().unwrap();
            let (done_tx, done_rx) = crate::channels::local_channel::new_bounded(2);
            let done_tx = Rc::new(done_tx);

            let mut tasks = Vec::new();
            for _ in 0..2 {
                let l = listener.clone();
                let tx = done_tx.clone();
                tasks.push(crate::spawn_local(async move {
                    let accepted = poll_fn(|cx| l.poll_shared_accept(cx)).await.unwrap();
                    let _stream = accepted.bind_to_executor();
                    tx.send(()).await.unwrap();
                }));
            }

            let _c1 = TcpStream::connect(addr).await.unwrap();
            crate::timer::timeout(Duration::from_secs(1), async {
                done_rx.recv().await.unwrap();
                Ok(())
            })
            .await
            .expect("first poll_shared_accept task did not accept first client");

            let _c2 = TcpStream::connect(addr).await.unwrap();
            crate::timer::timeout(Duration::from_secs(1), async {
                done_rx.recv().await.unwrap();
                Ok(())
            })
            .await
            .expect("second poll_shared_accept task was never woken for second client");

            for task in tasks {
                task.await;
            }
        });
    }

    /// Calling `accept` after an earlier `poll_shared_accept` left an accept
    /// request cached on the listener adopts that request rather than stranding
    /// the next connection behind it.
    #[test]
    fn accept_after_abandoned_poll_shared_accept_receives_connection() {
        test_executor!(async move {
            let listener = Rc::new(TcpListener::bind("127.0.0.1:0").unwrap());
            let addr = listener.local_addr().unwrap();

            let mut cx = Context::from_waker(std::task::Waker::noop());
            assert!(listener.poll_shared_accept(&mut cx).is_pending());

            let l = listener.clone();
            let accepter = crate::spawn_local(async move {
                let mut stream = l.accept().await.unwrap();
                let mut buf = [0u8; 2];
                stream.read_exact(&mut buf).await.unwrap();
                buf
            });

            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(b"ok").await.unwrap();

            let got = crate::timer::timeout(Duration::from_secs(1), async { Ok(accepter.await) })
                .await
                .expect("accept hung behind abandoned poll_shared_accept request");
            assert_eq!(&got, b"ok");
        });
    }

    /// Cancelling an `accept` that adopted an unsubmitted (`Enqueued`) source
    /// from `poll_shared_accept` restores it to the listener so the waiting
    /// `poll_shared_accept` task still wakes and accepts the next client.
    #[test]
    fn cancelled_adopting_accept_preserves_enqueued_poll_shared_accept_waiter() {
        test_executor!(async move {
            let listener = Rc::new(TcpListener::bind("127.0.0.1:0").unwrap());
            let addr = listener.local_addr().unwrap();
            let ready = Rc::new(Cell::new(false));

            let l = listener.clone();
            let ready_b = ready.clone();
            let task_b = crate::spawn_local(async move {
                let mut adopted = false;
                let accepted = poll_fn(|cx| {
                    let poll = l.poll_shared_accept(cx);
                    if !adopted {
                        adopted = true;
                        assert!(poll.is_pending());
                        assert!(matches!(
                            l.current_source
                                .borrow()
                                .as_ref()
                                .unwrap()
                                .inner
                                .borrow()
                                .enqueued
                                .as_ref()
                                .map(|e| e.status),
                            Some(crate::sys::source::EnqueuedStatus::Enqueued)
                        ));
                        {
                            let mut noop_cx = Context::from_waker(std::task::Waker::noop());
                            let mut adopt =
                                std::pin::pin!(futures_lite::future::poll_once(l.accept()));
                            assert!(matches!(
                                adopt.as_mut().poll(&mut noop_cx),
                                Poll::Ready(None)
                            ));
                        }
                        assert!(l.current_source.borrow().is_some());
                        ready_b.set(true);
                    }
                    poll
                })
                .await
                .unwrap();
                let mut stream = accepted.bind_to_executor();
                let mut buf = [0u8; 2];
                stream.read_exact(&mut buf).await.unwrap();
                buf
            });

            while !ready.get() {
                futures_lite::future::yield_now().await;
            }
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(b"ok").await.unwrap();

            let got = crate::timer::timeout(Duration::from_secs(1), async { Ok(task_b.await) })
                .await
                .expect("poll_shared_accept task hung after cancelled adopting accept");
            assert_eq!(&got, b"ok");
        });
    }

    /// When `accept` adopts a `poll_shared_accept` source (`S1`), another
    /// `poll_shared_accept` caller installs a replacement source (`S2`), and
    /// the adopting `accept` is then dropped, `S1`'s prior waiter is woken so
    /// both callers accept incoming clients cleanly.
    #[test]
    fn cancelled_adopting_accept_with_occupied_slot_wakes_prior_waiter() {
        LocalExecutorBuilder::new(crate::Placement::Unbound)
            .preempt_timer(Duration::from_secs(60))
            .make()
            .unwrap()
            .run(async move {
                let listener = Rc::new(TcpListener::bind("127.0.0.1:0").unwrap());
                let addr = listener.local_addr().unwrap();

                let b_polled = Rc::new(Cell::new(false));
                let l_b = listener.clone();
                let b_flag = b_polled.clone();
                let task_b = crate::spawn_local(async move {
                    let accepted = poll_fn(|cx| {
                        let poll = l_b.poll_shared_accept(cx);
                        if !b_flag.get() {
                            assert!(poll.is_pending());
                            b_flag.set(true);
                        }
                        poll
                    })
                    .await
                    .unwrap();
                    let mut stream = accepted.bind_to_executor();
                    let mut buf = [0u8; 2];
                    stream.read_exact(&mut buf).await.unwrap();
                    buf
                });

                while !b_polled.get() {
                    futures_lite::future::yield_now().await;
                }
                assert!(matches!(
                    listener
                        .current_source
                        .borrow()
                        .as_ref()
                        .unwrap()
                        .inner
                        .borrow()
                        .enqueued
                        .as_ref()
                        .map(|e| e.status),
                    Some(crate::sys::source::EnqueuedStatus::Enqueued)
                ));

                let mut accept_fut = Box::pin(listener.accept());
                assert!(futures_lite::future::poll_once(&mut accept_fut)
                    .await
                    .is_none());
                assert!(listener.current_source.borrow().is_none());

                let c_polled = Rc::new(Cell::new(false));
                let l_c = listener.clone();
                let c_flag = c_polled.clone();
                let task_c = crate::spawn_local(async move {
                    let accepted = poll_fn(|cx| {
                        let poll = l_c.poll_shared_accept(cx);
                        if !c_flag.get() {
                            assert!(poll.is_pending());
                            c_flag.set(true);
                        }
                        poll
                    })
                    .await
                    .unwrap();
                    let mut stream = accepted.bind_to_executor();
                    let mut buf = [0u8; 2];
                    stream.read_exact(&mut buf).await.unwrap();
                    buf
                });

                while !c_polled.get() {
                    futures_lite::future::yield_now().await;
                }
                assert!(listener.current_source.borrow().is_some());

                drop(accept_fut);

                let mut c1 = TcpStream::connect(addr).await.unwrap();
                c1.write_all(b"c1").await.unwrap();
                let mut c2 = TcpStream::connect(addr).await.unwrap();
                c2.write_all(b"c2").await.unwrap();

                let got_b =
                    crate::timer::timeout(Duration::from_secs(1), async { Ok(task_b.await) })
                        .await
                        .expect("prior poll_shared_accept task hung after occupied-slot drop");
                let got_c =
                    crate::timer::timeout(Duration::from_secs(1), async { Ok(task_c.await) })
                        .await
                        .expect(
                            "replacement poll_shared_accept task hung after occupied-slot drop",
                        );
                let mut results = [got_b, got_c];
                results.sort();
                assert_eq!(results, [*b"c1", *b"c2"]);
            });
    }

    /// Exercises shortening, lengthening, and clearing `read_timeout` while a
    /// read is already pending on `stream`.
    async fn assert_changing_read_timeout_while_pending_rearms<B: RxBuf + Unpin + 'static>(
        stream: Rc<RefCell<TcpStream<B>>>,
        peer: &mut TcpStream,
    ) {
        stream
            .borrow()
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let s = stream.clone();
        let reader = crate::spawn_local(async move {
            let mut buf = [0u8; 8];
            poll_fn(|cx| Pin::new(&mut *s.borrow_mut()).poll_read(cx, &mut buf)).await
        });
        Timer::new(Duration::from_millis(10)).await;
        let t0 = Instant::now();
        stream
            .borrow()
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let res = crate::timer::timeout(Duration::from_secs(1), async { Ok(reader.await) })
            .await
            .expect("pending read hung after shortening read_timeout");
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "shortened read_timeout did not fire promptly: {:?}",
            t0.elapsed()
        );

        stream
            .borrow()
            .set_read_timeout(Some(Duration::from_millis(40)))
            .unwrap();
        let s = stream.clone();
        let reader = crate::spawn_local(async move {
            let mut buf = [0u8; 8];
            poll_fn(|cx| Pin::new(&mut *s.borrow_mut()).poll_read(cx, &mut buf)).await
        });
        Timer::new(Duration::from_millis(10)).await;
        let t0 = Instant::now();
        stream
            .borrow()
            .set_read_timeout(Some(Duration::from_millis(150)))
            .unwrap();
        let res = crate::timer::timeout(Duration::from_secs(1), async { Ok(reader.await) })
            .await
            .expect("pending read hung after lengthening read_timeout");
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(
            t0.elapsed() >= Duration::from_millis(100),
            "lengthened read_timeout fired on old 40ms deadline: {:?}",
            t0.elapsed()
        );

        stream
            .borrow()
            .set_read_timeout(Some(Duration::from_millis(40)))
            .unwrap();
        let s = stream.clone();
        let polls = Rc::new(Cell::new(0usize));
        let reader_polls = polls.clone();
        let reader = crate::spawn_local(async move {
            let mut buf = [0u8; 2];
            let n = poll_fn(|cx| {
                let poll = Pin::new(&mut *s.borrow_mut()).poll_read(cx, &mut buf);
                if poll.is_pending() {
                    reader_polls.set(reader_polls.get() + 1);
                }
                poll
            })
            .await
            .unwrap();
            (n, buf)
        });
        Timer::new(Duration::from_millis(10)).await;
        let before = polls.get();
        assert!(
            before >= 1,
            "reader did not park pending before clearing read_timeout"
        );
        stream.borrow().set_read_timeout(None).unwrap();
        Timer::new(Duration::from_millis(20)).await;
        assert!(
            polls.get() > before,
            "clearing read_timeout did not wake and re-poll the pending reader"
        );
        Timer::new(Duration::from_millis(60)).await;
        peer.write_all(b"ok").await.unwrap();
        let (n, buf) = crate::timer::timeout(Duration::from_secs(1), async { Ok(reader.await) })
            .await
            .expect("cleared read_timeout did not receive late data");
        assert_eq!(n, 2);
        assert_eq!(&buf, b"ok");
    }

    /// Changing or clearing `read_timeout` while a read is already pending
    /// wakes the reader so it re-arms with the new deadline or waits without
    /// one, rather than dropping the deadline and hanging silently.
    #[test]
    fn changing_read_timeout_while_read_is_pending_rearms_deadline() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut peer = TcpStream::connect(addr).await.unwrap();
            let stream = Rc::new(RefCell::new(listener.accept().await.unwrap()));
            assert_changing_read_timeout_while_pending_rearms(stream, &mut peer).await;
        });
    }

    /// Changing or clearing `read_timeout` while a buffered completion read
    /// (`rx_source`) is pending wakes the reader to re-arm or clear its timer.
    #[test]
    fn changing_read_timeout_while_buffered_read_is_pending_rearms_deadline() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut peer = TcpStream::connect(addr).await.unwrap();
            let server = listener.accept().await.unwrap().buffered();
            assert!(!server.multishot_armed());
            let stream = Rc::new(RefCell::new(server));
            assert_changing_read_timeout_while_pending_rearms(stream, &mut peer).await;
        });
    }

    /// Changing or clearing `read_timeout` while a multishot receive
    /// (`rx_multi`) is pending wakes the reader to re-arm or clear its timer.
    #[test]
    fn changing_read_timeout_while_multishot_read_is_pending_rearms_deadline() {
        LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut peer = TcpStream::connect(addr).await.unwrap();
                let server = listener.accept().await.unwrap().buffered();
                assert!(server.multishot_armed());
                let stream = Rc::new(RefCell::new(server));
                assert_changing_read_timeout_while_pending_rearms(stream.clone(), &mut peer).await;
                assert!(stream.borrow().multishot_armed());
            });
    }

    /// Changing `write_timeout` while a write is already pending wakes the
    /// writer so it re-arms with the new deadline.
    #[test]
    fn changing_write_timeout_while_write_is_pending_rearms_deadline() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let peer = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap();
            server
                .set_write_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            arm_write_timeout(&mut server, &peer).await;

            let stream = Rc::new(RefCell::new(server));
            let s = stream.clone();
            let writer = crate::spawn_local(async move {
                let chunk = vec![0x55u8; 64 * 1024];
                poll_fn(|cx| Pin::new(&mut *s.borrow_mut()).poll_write(cx, &chunk)).await
            });
            Timer::new(Duration::from_millis(10)).await;
            let t0 = Instant::now();
            stream
                .borrow()
                .set_write_timeout(Some(Duration::from_millis(30)))
                .unwrap();
            let res = crate::timer::timeout(Duration::from_secs(1), async { Ok(writer.await) })
                .await
                .expect("pending write hung after shortening write_timeout");
            assert_eq!(res.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert!(
                t0.elapsed() < Duration::from_millis(200),
                "shortened write_timeout did not fire promptly: {:?}",
                t0.elapsed()
            );
        });
    }

    /// Peeking into a zero-length slice returns `Ok(0)` immediately even when
    /// a buffered completion read (`rx_source`) is still pending.
    #[test]
    fn peek_empty_buffer_with_pending_completion_read_returns_immediately() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let _peer = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap().buffered();

            let mut small = [0u8; 4];
            assert!(futures_lite::future::poll_once(server.read(&mut small))
                .await
                .is_none());

            let peeked = futures_lite::future::poll_once(server.peek(&mut [])).await;
            assert_eq!(
                peeked
                    .expect("peek(&mut []) blocked on pending rx_source")
                    .unwrap(),
                0
            );
        });
    }

    /// `peek` on a non-buffered stream honors `read_timeout`.
    #[test]
    fn peek_honors_read_timeout_unbuffered() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let _peer = TcpStream::connect(addr).await.unwrap();
            let server = listener.accept().await.unwrap();
            server
                .set_read_timeout(Some(Duration::from_millis(30)))
                .unwrap();

            let mut buf = [0u8; 8];
            let res = crate::timer::timeout(Duration::from_secs(1), async {
                Ok(server.peek(&mut buf).await)
            })
            .await
            .expect("unbuffered peek ignored read_timeout");
            let err: io::Error = res.unwrap_err().into();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        });
    }

    /// `peek` waiting on a pending completion read (`rx_source`) honors
    /// `read_timeout` without discarding the in-flight read.
    #[test]
    fn peek_honors_read_timeout_with_pending_completion_read() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut peer = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap().buffered();
            assert!(!server.multishot_armed());

            let mut small = [0u8; 4];
            assert!(futures_lite::future::poll_once(server.read(&mut small))
                .await
                .is_none());

            server
                .set_read_timeout(Some(Duration::from_millis(30)))
                .unwrap();
            let mut peek_buf = [0u8; 4];
            let res = crate::timer::timeout(Duration::from_secs(1), async {
                Ok(server.peek(&mut peek_buf).await)
            })
            .await
            .expect("completion-read peek ignored read_timeout");
            let err: io::Error = res.unwrap_err().into();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);

            server.set_read_timeout(None).unwrap();
            peer.write_all(b"late").await.unwrap();
            server.read_exact(&mut small).await.unwrap();
            assert_eq!(&small, b"late");
        });
    }

    /// `peek` on a multishot-armed buffered stream honors `read_timeout` and
    /// delivers subsequent arrivals cleanly.
    #[test]
    fn peek_honors_read_timeout_multishot() {
        crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut peer = TcpStream::connect(addr).await.unwrap();
                let mut server = listener.accept().await.unwrap().buffered();
                assert!(server.multishot_armed());

                server
                    .set_read_timeout(Some(Duration::from_millis(30)))
                    .unwrap();
                let mut peek_buf = [0u8; 4];
                let res = crate::timer::timeout(Duration::from_secs(1), async {
                    Ok(server.peek(&mut peek_buf).await)
                })
                .await
                .expect("multishot peek ignored read_timeout");
                let err: io::Error = res.unwrap_err().into();
                assert_eq!(err.kind(), io::ErrorKind::TimedOut);

                server.set_read_timeout(None).unwrap();
                peer.write_all(b"late").await.unwrap();
                let n = server.peek(&mut peek_buf).await.unwrap();
                assert_eq!(&peek_buf[..n], b"late");
                let mut got = [0u8; 4];
                server.read_exact(&mut got).await.unwrap();
                assert_eq!(&got, b"late");
            });
    }

    /// Design guard: cancelling a timed `peek` cleans up its own timer without
    /// touching the stream's `read_timeout` state or causing a later `read` to
    /// time out early.
    #[test]
    fn cancelled_peek_with_read_timeout_does_not_poison_read() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let _peer = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap();
            server
                .set_read_timeout(Some(Duration::from_millis(40)))
                .unwrap();

            let mut buf = [0u8; 8];
            assert!(futures_lite::future::poll_once(server.peek(&mut buf))
                .await
                .is_none());
            assert!(
                server.stream.read_timeout_handle().is_none(),
                "peek must not mutate stream.read_timeout"
            );

            Timer::new(Duration::from_millis(70)).await;
            assert!(
                futures_lite::future::poll_once(server.read(&mut buf))
                    .await
                    .is_none(),
                "later read timed out on cancelled peek's deadline"
            );
        });
    }

    /// Two tasks concurrently peeking the same stream with `read_timeout` set
    /// each maintain an independent timer and both observe `TimedOut`.
    #[test]
    fn two_tasks_peeking_with_read_timeout_both_time_out() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let _peer = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap().buffered();
            let mut small = [0u8; 4];
            assert!(futures_lite::future::poll_once(server.read(&mut small))
                .await
                .is_none());
            server
                .set_read_timeout(Some(Duration::from_millis(30)))
                .unwrap();

            let stream = Rc::new(server);
            let peekers: Vec<_> = (0..2)
                .map(|_| {
                    let stream = stream.clone();
                    crate::spawn_local(async move {
                        let mut p = [0u8; 4];
                        stream.peek(&mut p).await
                    })
                })
                .collect();

            for peeker in peekers {
                let res = crate::timer::timeout(Duration::from_secs(1), async { Ok(peeker.await) })
                    .await
                    .expect("concurrent timed peek hung");
                let err: io::Error = res.unwrap_err().into();
                assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            }
        });
    }

    /// `read_uninit`, `poll_read_uninit`, and `read_vec` initialize only the
    /// returned prefix, short-circuit zero-length slices, tolerate mid-flight
    /// cancellation with buffer replacement, honor `read_timeout`, and work
    /// across `NonBuffered`, `Preallocated`, and `TcpReadHalf`.
    ///
    /// `poison` is pre-filled with `0xCC` sentinel bytes before `read_uninit`,
    /// which leaves the unread tail initialized and untouched, making
    /// `MaybeUninit::assume_init` on `&poison[5..]` sound.
    #[test]
    fn read_uninit_and_read_vec_across_modes_and_cancellation() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap();

            let mut empty: [MaybeUninit<u8>; 0] = [];
            assert_eq!(server.read_uninit(&mut empty).await.unwrap().len(), 0);

            {
                let mut doomed = [MaybeUninit::<u8>::uninit(); 16];
                assert!(
                    futures_lite::future::poll_once(server.read_uninit(&mut doomed))
                        .await
                        .is_none()
                );
            }

            client.write_all(b"hello").await.unwrap();
            let mut poison = [MaybeUninit::new(0xCCu8); 16];
            let got = server.read_uninit(&mut poison).await.unwrap();
            assert_eq!(got, b"hello");
            for tail in &poison[5..] {
                assert_eq!(unsafe { tail.assume_init() }, 0xCC);
            }

            let mut v = Vec::new();
            client.write_all(b"world!").await.unwrap();
            while v.len() < 6 {
                let n = server.read_vec(&mut v).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&v, b"world!");
            v.reserve(32);
            client.write_all(b"-more").await.unwrap();
            while v.len() < 11 {
                let n = server.read_vec(&mut v).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&v, b"world!-more");

            server
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let mut timed = [MaybeUninit::<u8>::uninit(); 8];
            let err = server.read_uninit(&mut timed).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            server.set_read_timeout(None).unwrap();

            let (mut rx, tx) = server.buffered_with(Preallocated::new(32)).split();
            {
                let mut cancelled = [MaybeUninit::<u8>::uninit(); 4];
                assert!(
                    futures_lite::future::poll_once(rx.read_uninit(&mut cancelled))
                        .await
                        .is_none()
                );
            }
            assert_eq!(rx.read_uninit(&mut empty).await.unwrap().len(), 0);

            client.write_all(b"buffered-half").await.unwrap();
            let mut out = Vec::with_capacity(32);
            while out.len() < 13 {
                let n = rx.read_vec(&mut out).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&out, b"buffered-half");

            drop(client);
            let mut server = TcpStream::reunite(rx, tx).unwrap();
            assert!(server.read_uninit(&mut timed).await.unwrap().is_empty());
            assert!(server.read_uninit(&mut timed).await.unwrap().is_empty());
        });
    }

    /// `read_buf` and `poll_read_buf` read directly into `bytes::BytesMut`
    /// without zero-filling, short-circuit when no remaining writable capacity
    /// exists, and advance cleanly on `TcpStream` and `TcpReadHalf`.
    #[cfg(feature = "bytes")]
    #[test]
    fn read_buf_bytes_mut_tcp_and_read_half() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap();

            let mut limited = bytes::BufMut::limit(bytes::BytesMut::with_capacity(16), 0);
            assert_eq!(server.read_buf(&mut limited).await.unwrap(), 0);

            let mut buf = bytes::BytesMut::with_capacity(64);
            client.write_all(b"kafka-frame").await.unwrap();
            while buf.len() < 11 {
                let n = server.read_buf(&mut buf).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&buf[..], b"kafka-frame");

            let (mut rx, _tx) = server.split();
            client.write_all(b"-tail").await.unwrap();
            while buf.len() < 16 {
                let n = rx.read_buf(&mut buf).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&buf[..], b"kafka-frame-tail");

            drop(client);
            assert_eq!(rx.read_buf(&mut buf).await.unwrap(), 0);
        });
    }

    /// Empty slice arrays and all-empty slices succeed immediately without
    /// touching the socket, and mixed leading, middle, and trailing empty
    /// slices preserve exact byte order across single- and multi-slice sends.
    #[test]
    fn tcp_write_all_vectored_handles_empty_and_mixed_slices() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (client, server) = futures::join!(TcpStream::connect(addr), listener.accept());
            let (mut client, mut server) = (client.unwrap(), server.unwrap());

            client.write_all_vectored(&mut []).await.unwrap();
            client
                .write_all_vectored(&mut [IoSlice::new(&[]), IoSlice::new(&[])])
                .await
                .unwrap();

            let mut single_surrounded =
                [IoSlice::new(&[]), IoSlice::new(b"one"), IoSlice::new(&[])];
            client
                .write_all_vectored(&mut single_surrounded)
                .await
                .unwrap();

            let mut mixed = [
                IoSlice::new(&[]),
                IoSlice::new(b"-two-"),
                IoSlice::new(&[]),
                IoSlice::new(b"three"),
                IoSlice::new(&[]),
            ];
            client.write_all_vectored(&mut mixed).await.unwrap();
            client.close().await.unwrap();

            let mut received = Vec::new();
            server.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, b"one-two-three");
        });
    }

    /// A 4-byte frame header plus a large payload forces partial writes across
    /// a full send buffer on both `TcpStream` and `TcpWriteHalf`, exercising
    /// both multi-slice `sendmsg` and single-slice `yolo_send` continuations.
    #[test]
    fn tcp_write_all_vectored_large_framed_and_write_half_parity() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (client, server) = futures::join!(TcpStream::connect(addr), listener.accept());
            let (mut client, mut server) = (client.unwrap(), server.unwrap());

            let payload: Vec<u8> = (0..(2 * 1024 * 1024)).map(|i| (i % 251) as u8).collect();
            let header = (payload.len() as u32).to_be_bytes();
            let expected_frame_len = header.len() + payload.len();

            let reader = crate::spawn_local(async move {
                let mut got = Vec::with_capacity(expected_frame_len * 2);
                let mut scratch = vec![0u8; 16 * 1024];
                loop {
                    let n = server.read(&mut scratch).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&scratch[..n]);
                }
                got
            })
            .detach();

            let mut frame1 = [IoSlice::new(&header), IoSlice::new(&payload)];
            client.write_all_vectored(&mut frame1).await.unwrap();

            let (_rx_half, mut tx_half) = client.split();
            let mut frame2 = [IoSlice::new(&header), IoSlice::new(&payload)];
            tx_half.write_all_vectored(&mut frame2).await.unwrap();
            tx_half.close().await.unwrap();

            let received = reader.await.unwrap();
            assert_eq!(received.len(), expected_frame_len * 2);
            assert_eq!(&received[..4], &header);
            assert_eq!(&received[4..expected_frame_len], payload.as_slice());
            assert_eq!(
                &received[expected_frame_len..expected_frame_len + 4],
                &header
            );
            assert_eq!(&received[expected_frame_len + 4..], payload.as_slice());
        });
    }

    /// More than `UIO_MAXIOV` slices still write completely in order across
    /// multiple syscalls.
    #[test]
    fn tcp_write_all_vectored_exceeds_uio_maxiov() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (client, server) = futures::join!(TcpStream::connect(addr), listener.accept());
            let (mut client, mut server) = (client.unwrap(), server.unwrap());

            let count = (libc::UIO_MAXIOV as usize) + 64;
            let bytes: Vec<u8> = (0..count).map(|i| (i % 253) as u8).collect();
            let mut slices: Vec<IoSlice<'_>> = bytes.chunks(1).map(IoSlice::new).collect();

            let reader = crate::spawn_local(async move {
                let mut got = Vec::new();
                server.read_to_end(&mut got).await.unwrap();
                got
            })
            .detach();

            client.write_all_vectored(&mut slices).await.unwrap();
            client.close().await.unwrap();
            assert_eq!(reader.await.unwrap(), bytes);
        });
    }

    /// Writing to a stalled peer with a full send buffer times out when a
    /// write timeout is configured.
    #[test]
    fn tcp_write_all_vectored_honors_write_timeout() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (client, server) = futures::join!(TcpStream::connect(addr), listener.accept());
            let (mut client, _stalled_server) = (client.unwrap(), server.unwrap());

            let small_buf: libc::c_int = 16 * 1024;
            let rc = unsafe {
                libc::setsockopt(
                    client.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&small_buf as *const libc::c_int).cast::<libc::c_void>(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            assert_eq!(rc, 0);

            client
                .set_write_timeout(Some(Duration::from_millis(30)))
                .unwrap();

            let header = [0xAAu8; 4];
            let body = vec![0xBBu8; 256 * 1024];
            let err = crate::timer::timeout(Duration::from_secs(5), async {
                for _ in 0..64 {
                    let mut bufs = [IoSlice::new(&header), IoSlice::new(&body)];
                    if let Err(err) = client.write_all_vectored(&mut bufs).await {
                        return Ok(err);
                    }
                }
                panic!("write_all_vectored never filled the send buffer");
            })
            .await
            .expect("write_all_vectored write timeout never fired");
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        });
    }

    /// Writing vectored buffers to a peer that has already closed fails with
    /// `BrokenPipe` (or `ConnectionReset` first) instead of looping forever.
    #[test]
    fn tcp_write_all_vectored_reports_closed_peer() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (client, server) = futures::join!(TcpStream::connect(addr), listener.accept());
            let (mut client, server) = (client.unwrap(), server.unwrap());
            drop(server);

            let mut saw_broken_pipe = false;
            for _ in 0..100 {
                let mut bufs = [IoSlice::new(b"hdr"), IoSlice::new(b"payload")];
                match client.write_all_vectored(&mut bufs).await {
                    Ok(()) => {
                        Timer::new(Duration::from_millis(1)).await;
                    }
                    Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
                    Err(err) => {
                        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
                        saw_broken_pipe = true;
                        break;
                    }
                }
            }
            assert!(saw_broken_pipe, "closed peer was never reported");
        });
    }

    /// Exercises shortening, lengthening, and clearing `read_timeout` while
    /// `poll_read_uninit` is already pending via `Rc<RefCell<TcpStream<B>>>`,
    /// confirming re-arming and untouched poison tail on late delivery.
    async fn assert_changing_read_timeout_while_read_uninit_pending_rearms<B: RxBuf + 'static>(
        stream: Rc<RefCell<TcpStream<B>>>,
        peer: &mut TcpStream,
    ) {
        stream
            .borrow()
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let s = stream.clone();
        let reader = crate::spawn_local(async move {
            let mut buf = [MaybeUninit::<u8>::uninit(); 8];
            poll_fn(|cx| s.borrow_mut().poll_read_uninit(cx, &mut buf)).await
        });
        Timer::new(Duration::from_millis(10)).await;
        let t0 = Instant::now();
        stream
            .borrow()
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let res = crate::timer::timeout(Duration::from_secs(1), async { Ok(reader.await) })
            .await
            .expect("pending read_uninit hung after shortening read_timeout");
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "shortened read_timeout on read_uninit did not fire promptly: {:?}",
            t0.elapsed()
        );

        stream
            .borrow()
            .set_read_timeout(Some(Duration::from_millis(40)))
            .unwrap();
        let s = stream.clone();
        let reader = crate::spawn_local(async move {
            let mut buf = [MaybeUninit::<u8>::uninit(); 8];
            poll_fn(|cx| s.borrow_mut().poll_read_uninit(cx, &mut buf)).await
        });
        Timer::new(Duration::from_millis(10)).await;
        let t0 = Instant::now();
        stream
            .borrow()
            .set_read_timeout(Some(Duration::from_millis(150)))
            .unwrap();
        let res = crate::timer::timeout(Duration::from_secs(1), async { Ok(reader.await) })
            .await
            .expect("pending read_uninit hung after lengthening read_timeout");
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(
            t0.elapsed() >= Duration::from_millis(100),
            "lengthened read_timeout on read_uninit fired on old deadline: {:?}",
            t0.elapsed()
        );

        stream
            .borrow()
            .set_read_timeout(Some(Duration::from_millis(40)))
            .unwrap();
        let s = stream.clone();
        let polls = Rc::new(Cell::new(0usize));
        let reader_polls = polls.clone();
        let reader = crate::spawn_local(async move {
            let mut buf = [MaybeUninit::new(0xCCu8); 8];
            let n = poll_fn(|cx| {
                let poll = s.borrow_mut().poll_read_uninit(cx, &mut buf);
                if poll.is_pending() {
                    reader_polls.set(reader_polls.get() + 1);
                }
                poll
            })
            .await
            .unwrap();
            (n, buf)
        });
        Timer::new(Duration::from_millis(10)).await;
        let before = polls.get();
        assert!(before >= 1, "read_uninit did not park before clearing");
        stream.borrow().set_read_timeout(None).unwrap();
        Timer::new(Duration::from_millis(20)).await;
        assert!(
            polls.get() > before,
            "clearing read_timeout did not wake pending read_uninit"
        );
        Timer::new(Duration::from_millis(60)).await;
        peer.write_all(b"ok").await.unwrap();
        let (n, buf) = crate::timer::timeout(Duration::from_secs(1), async { Ok(reader.await) })
            .await
            .expect("cleared read_timeout on read_uninit did not receive late data");
        assert_eq!(n, 2);
        let init = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        assert_eq!(init, b"ok");
        for tail in &buf[n..] {
            assert_eq!(unsafe { tail.assume_init() }, 0xCC);
        }
    }

    /// Live `set_read_timeout` mid-wait updates on `read_uninit` work across
    /// `NonBuffered`, buffered completion (`rx_source`), and multishot
    /// (`rx_multi`) streams.
    #[test]
    fn changing_read_timeout_while_read_uninit_is_pending_rearms_across_modes() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut peer = TcpStream::connect(addr).await.unwrap();
            let stream = Rc::new(RefCell::new(listener.accept().await.unwrap()));
            assert_changing_read_timeout_while_read_uninit_pending_rearms(stream, &mut peer).await;

            let mut peer_buf = TcpStream::connect(addr).await.unwrap();
            let buffered = listener.accept().await.unwrap().buffered();
            assert!(!buffered.multishot_armed());
            let stream_buf = Rc::new(RefCell::new(buffered));
            assert_changing_read_timeout_while_read_uninit_pending_rearms(
                stream_buf,
                &mut peer_buf,
            )
            .await;
        });

        LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut peer = TcpStream::connect(addr).await.unwrap();
                let server = listener.accept().await.unwrap().buffered();
                assert!(server.multishot_armed());
                let stream = Rc::new(RefCell::new(server));
                assert_changing_read_timeout_while_read_uninit_pending_rearms(
                    stream.clone(),
                    &mut peer,
                )
                .await;
                assert!(stream.borrow().multishot_armed());
            });
    }

    /// Polls `read_uninit` once against a stack-local `[MaybeUninit<u8>; 32]`,
    /// drops the future while pending, and overwrites the stack buffer before
    /// returning so no caller pointer could safely have escaped to the kernel.
    #[inline(never)]
    async fn poll_once_and_clobber_stack_uninit<B: RxBuf>(stream: &mut TcpStream<B>) {
        let mut stack_buf = [MaybeUninit::new(0xEEu8); 32];
        assert!(
            futures_lite::future::poll_once(stream.read_uninit(&mut stack_buf))
                .await
                .is_none()
        );
        stack_buf.fill(MaybeUninit::new(0xDDu8));
        std::hint::black_box(&stack_buf);
    }

    /// Dropping a `read_uninit` future backed by a stack `[MaybeUninit<u8>; N]`
    /// mid-flight across `NonBuffered`, `Preallocated` (`rx_source`), and
    /// `RecvBuffers` (`rx_multi`) never leaves a dangling pointer in the ring
    /// and delivers exact bytes into a fresh replacement buffer.
    #[test]
    fn read_uninit_stack_buffer_cancelled_mid_flight_and_replaced_across_modes() {
        let payload = b"stack-safe-payload";

        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let mut client = TcpStream::connect(addr).await.unwrap();
            let mut server = listener.accept().await.unwrap();
            poll_once_and_clobber_stack_uninit(&mut server).await;
            Timer::new(Duration::from_millis(10)).await;
            client.write_all(payload).await.unwrap();
            let mut fresh = [MaybeUninit::new(0xAAu8); 64];
            let mut got = Vec::new();
            while got.len() < payload.len() {
                let slice = server.read_uninit(&mut fresh).await.unwrap();
                let n = slice.len();
                assert!(n > 0);
                got.extend_from_slice(slice);
                for tail in &fresh[n..] {
                    assert_eq!(unsafe { tail.assume_init() }, 0xAA);
                }
            }
            assert_eq!(&got, payload);

            let mut client_buf = TcpStream::connect(addr).await.unwrap();
            let mut server_buf = listener
                .accept()
                .await
                .unwrap()
                .buffered_with(Preallocated::new(128));
            assert!(!server_buf.multishot_armed());
            poll_once_and_clobber_stack_uninit(&mut server_buf).await;
            assert!(
                server_buf.stream.rx_source_pending(),
                "buffered cancel test should have created a pending rx_source"
            );
            Timer::new(Duration::from_millis(10)).await;
            client_buf.write_all(payload).await.unwrap();
            let mut fresh_buf = [MaybeUninit::new(0xAAu8); 64];
            let mut got_buf = Vec::new();
            while got_buf.len() < payload.len() {
                let slice = server_buf.read_uninit(&mut fresh_buf).await.unwrap();
                let n = slice.len();
                assert!(n > 0);
                got_buf.extend_from_slice(slice);
                for tail in &fresh_buf[n..] {
                    assert_eq!(unsafe { tail.assume_init() }, 0xAA);
                }
            }
            assert_eq!(&got_buf, payload);
        });

        LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut client = TcpStream::connect(addr).await.unwrap();
                let mut server = listener
                    .accept()
                    .await
                    .unwrap()
                    .buffered_with(Preallocated::new(32));
                assert!(server.multishot_armed());

                poll_once_and_clobber_stack_uninit(&mut server).await;
                Timer::new(Duration::from_millis(10)).await;
                client.write_all(payload).await.unwrap();

                let mut fresh = [MaybeUninit::new(0xAAu8); 64];
                let mut got = Vec::new();
                while got.len() < payload.len() {
                    let slice = server.read_uninit(&mut fresh).await.unwrap();
                    let n = slice.len();
                    assert!(n > 0);
                    got.extend_from_slice(slice);
                    for tail in &fresh[n..] {
                        assert_eq!(unsafe { tail.assume_init() }, 0xAA);
                    }
                }
                assert_eq!(&got, payload);
                let held = crate::executor()
                    .reactor()
                    .sys
                    .recv_buffers()
                    .map(|b| b.borrow().held())
                    .unwrap_or(0);
                assert_eq!(held, 0);
            });
    }

    /// Stress-tests dropping and cancelling `rx_multi` streams across every
    /// lifecycle and error transition (`Enqueued`, `Dispatched`, `ENOBUFS`,
    /// throttled `ECANCELED`, `EINVAL` bundled/plain downgrade, and
    /// `rx_multi_parked`), asserting zero leaked provided buffers and healthy
    /// sibling reads afterward.
    #[test]
    fn rx_multi_drop_and_cancel_stress_across_all_terminal_states() {
        let buffers_held = || {
            crate::executor()
                .reactor()
                .sys
                .recv_buffers()
                .expect("provided buffers pool should be registered")
                .borrow()
                .held()
        };

        LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();

                let (_w_enq, r_enq) = (
                    TcpStream::connect(addr).await.unwrap(),
                    listener.accept().await.unwrap().buffered(),
                );
                assert!(r_enq.multishot_armed());
                drop(r_enq);

                let (mut w_disp, mut r_disp) = (
                    TcpStream::connect(addr).await.unwrap(),
                    listener
                        .accept()
                        .await
                        .unwrap()
                        .buffered_with(Preallocated::new(256)),
                );
                Timer::new(Duration::from_millis(10)).await;
                w_disp.write_all(&[0x33u8; 160]).await.unwrap();
                Timer::new(Duration::from_millis(10)).await;
                let mut partial = [MaybeUninit::<u8>::uninit(); 40];
                let got = r_disp.read_uninit(&mut partial).await.unwrap();
                assert_eq!(got.len(), 40);
                drop(r_disp);
                drop(w_disp);

                let (mut w_thr, mut r_thr) = (
                    TcpStream::connect(addr).await.unwrap(),
                    listener.accept().await.unwrap().buffered(),
                );
                r_thr.stream.throttle_multishot();
                r_thr
                    .stream
                    .end_multishot_with(io::Error::from_raw_os_error(libc::ECANCELED), false);
                w_thr.write_all(b"after-throttle").await.unwrap();
                let mut tbuf = [MaybeUninit::<u8>::uninit(); 32];
                let got = r_thr.read_uninit(&mut tbuf).await.unwrap();
                assert_eq!(got, b"after-throttle");
                assert!(r_thr.multishot_armed());
                r_thr.stream.throttle_multishot();
                r_thr
                    .stream
                    .end_multishot_with(io::Error::from_raw_os_error(libc::ECANCELED), false);
                drop(r_thr);
                drop(w_thr);

                let (w_einv_drop, r_einv_drop) = (
                    TcpStream::connect(addr).await.unwrap(),
                    listener.accept().await.unwrap().buffered(),
                );
                r_einv_drop
                    .stream
                    .end_multishot_with(io::Error::from_raw_os_error(libc::EINVAL), true);
                drop(r_einv_drop);
                w_einv_drop.shutdown(Shutdown::Both).await.ok();

                let (mut w_park, mut r_park) = (
                    TcpStream::connect(addr).await.unwrap(),
                    listener
                        .accept()
                        .await
                        .unwrap()
                        .buffered_with(Preallocated::new(32)),
                );
                r_park.park_multishot();
                let big_payload = vec![0x77u8; 128];
                w_park.write_all(&big_payload).await.unwrap();
                let mut big_buf = [MaybeUninit::<u8>::uninit(); 256];
                let mut got_park = Vec::new();
                while got_park.len() < big_payload.len() {
                    let s = r_park.read_uninit(&mut big_buf).await.unwrap();
                    assert!(!s.is_empty());
                    got_park.extend_from_slice(s);
                }
                assert_eq!(got_park, big_payload);
                assert!(r_park.multishot_armed() && !r_park.multishot_parked());
                r_park.park_multishot();
                poll_once_and_clobber_stack_uninit(&mut r_park).await;
                drop(r_park);
                drop(w_park);

                Timer::new(Duration::from_millis(20)).await;
                assert_eq!(buffers_held(), 0, "leaked provided buffers after drops");

                let (mut w_sib, mut r_sib) = (
                    TcpStream::connect(addr).await.unwrap(),
                    listener.accept().await.unwrap().buffered(),
                );
                w_sib.write_all(b"sibling-intact").await.unwrap();
                let mut sbuf = [MaybeUninit::<u8>::uninit(); 32];
                let got = r_sib.read_uninit(&mut sbuf).await.unwrap();
                assert_eq!(got, b"sibling-intact");
                assert_eq!(buffers_held(), 0);
                drop(r_sib);
                drop(w_sib);

                let (mut w_einv, mut r_einv) = (
                    TcpStream::connect(addr).await.unwrap(),
                    listener.accept().await.unwrap().buffered(),
                );
                r_einv
                    .stream
                    .end_multishot_with(io::Error::from_raw_os_error(libc::EINVAL), true);
                w_einv.write_all(b"plain-ok").await.unwrap();
                let mut ebuf = [MaybeUninit::<u8>::uninit(); 16];
                let got = r_einv.read_uninit(&mut ebuf).await.unwrap();
                assert_eq!(got, b"plain-ok");
                assert!(r_einv.multishot_armed());
                let pool = crate::executor()
                    .reactor()
                    .sys
                    .recv_buffers()
                    .expect("provided buffers pool should be registered before EINVAL");
                r_einv
                    .stream
                    .end_multishot_with(io::Error::from_raw_os_error(libc::EINVAL), false);
                w_einv.write_all(b"fallback-ok").await.unwrap();
                let got = r_einv.read_uninit(&mut ebuf).await.unwrap();
                assert_eq!(got, b"fallback-ok");
                assert!(!r_einv.multishot_armed());
                assert!(
                    crate::executor().reactor().sys.recv_buffers().is_none(),
                    "plain EINVAL should disable recv_buffers on the reactor"
                );
                drop(r_einv);
                drop(w_einv);
                Timer::new(Duration::from_millis(20)).await;
                assert_eq!(
                    pool.borrow().held(),
                    0,
                    "leaked provided buffers after EINVAL"
                );
            });

        LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(4, 32))
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();

                let _ = crate::executor().io_stats();
                let (mut w_enobufs, mut r_enobufs) = (
                    TcpStream::connect(addr).await.unwrap(),
                    listener
                        .accept()
                        .await
                        .unwrap()
                        .buffered_with(Preallocated::new(512)),
                );
                let payload: Vec<u8> = (0..512usize).map(|i| (i % 251) as u8).collect();
                w_enobufs.write_all(&payload).await.unwrap();
                Timer::new(Duration::from_millis(20)).await;

                let mut got = Vec::with_capacity(payload.len());
                let mut buf = [MaybeUninit::<u8>::uninit(); 64];
                while got.len() < payload.len() {
                    let s = r_enobufs.read_uninit(&mut buf).await.unwrap();
                    assert!(!s.is_empty());
                    got.extend_from_slice(s);
                }
                assert_eq!(got, payload);
                assert!(
                    crate::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted()
                        > 0
                );

                let (mut w_drop, r_drop) = (
                    TcpStream::connect(addr).await.unwrap(),
                    listener
                        .accept()
                        .await
                        .unwrap()
                        .buffered_with(Preallocated::new(512)),
                );
                w_drop.write_all(&payload).await.unwrap();
                Timer::new(Duration::from_millis(20)).await;
                drop(r_drop);
                drop(w_drop);
                Timer::new(Duration::from_millis(20)).await;
                assert_eq!(
                    buffers_held(),
                    0,
                    "leaked provided buffers after ENOBUFS drop"
                );
            });
    }

    /// Enabling, inspecting, updating, and disabling `SO_KEEPALIVE` through
    /// `TcpStream` and `TcpWriteHalf` round-trips kernel parameters accurately.
    #[test]
    fn tcp_stream_and_write_half_keepalive_round_trip() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stream = TcpStream::connect(addr).await.unwrap();
            let _accepted = listener.accept().await.unwrap();

            assert_eq!(stream.keepalive().unwrap(), None);

            stream.set_keepalive(Some(TcpKeepalive::new())).unwrap();
            let defaults = stream.keepalive().unwrap().expect("keepalive enabled");
            assert!(defaults.time().unwrap() >= Duration::from_secs(1));
            assert!(defaults.interval().unwrap() >= Duration::from_secs(1));
            assert!(defaults.retries().unwrap() >= 1);

            let custom = TcpKeepalive::new()
                .with_time(Duration::from_secs(42))
                .with_interval(Duration::from_secs(7))
                .with_retries(4);
            stream.set_keepalive(Some(custom)).unwrap();
            assert_eq!(stream.keepalive().unwrap(), Some(custom));

            let (_rx, tx) = stream.split();
            assert_eq!(tx.keepalive().unwrap(), Some(custom));
            let updated = TcpKeepalive::new()
                .with_time(Duration::from_secs(90))
                .with_interval(Duration::from_secs(15))
                .with_retries(3);
            tx.set_keepalive(Some(updated)).unwrap();
            assert_eq!(tx.keepalive().unwrap(), Some(updated));
            tx.set_keepalive(None).unwrap();
            assert_eq!(tx.keepalive().unwrap(), None);
        });
    }

    /// Invalid keepalive parameters (zero, sub-second, overflow, or exceeding
    /// Linux kernel bounds) fail with `InvalidInput` and never leave
    /// `SO_KEEPALIVE` unexpectedly enabled on a socket that had it disabled.
    #[test]
    fn tcp_keepalive_rejects_invalid_params_without_enabling() {
        test_executor!(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stream = TcpStream::connect(addr).await.unwrap();
            let _accepted = listener.accept().await.unwrap();

            let invalid_cases = [
                TcpKeepalive::new().with_time(Duration::ZERO),
                TcpKeepalive::new().with_time(Duration::from_millis(500)),
                TcpKeepalive::new().with_time(Duration::MAX),
                TcpKeepalive::new().with_interval(Duration::ZERO),
                TcpKeepalive::new().with_interval(Duration::from_millis(999)),
                TcpKeepalive::new().with_interval(Duration::MAX),
                TcpKeepalive::new().with_retries(0),
                TcpKeepalive::new().with_retries(u32::MAX),
                TcpKeepalive::new().with_time(Duration::from_secs(32_768)),
                TcpKeepalive::new().with_interval(Duration::from_secs(32_768)),
                TcpKeepalive::new().with_retries(128),
                TcpKeepalive::new()
                    .with_time(Duration::from_secs(30))
                    .with_retries(1000),
            ];

            for case in invalid_cases {
                let err = stream.set_keepalive(Some(case)).unwrap_err();
                let io_err: io::Error = err.into();
                assert_eq!(
                    io_err.kind(),
                    io::ErrorKind::InvalidInput,
                    "expected InvalidInput for {case:?}, got {io_err:?}"
                );
                assert_eq!(
                    stream.keepalive().unwrap(),
                    None,
                    "failed set_keepalive({case:?}) left SO_KEEPALIVE enabled"
                );
            }

            let max_valid = TcpKeepalive::new()
                .with_time(Duration::from_secs(32_767))
                .with_interval(Duration::from_secs(32_767))
                .with_retries(127);
            stream.set_keepalive(Some(max_valid)).unwrap();
            assert_eq!(stream.keepalive().unwrap(), Some(max_valid));

            let partial_err = stream
                .set_keepalive(Some(
                    TcpKeepalive::new()
                        .with_time(Duration::from_secs(30))
                        .with_retries(128),
                ))
                .unwrap_err();
            let partial_io: io::Error = partial_err.into();
            assert_eq!(partial_io.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(
                stream.keepalive().unwrap(),
                Some(max_valid),
                "rejected keepalive update must not partially mutate existing TCP_KEEPIDLE"
            );
        });
    }

    /// Keepalive configured via `TcpListenerBuilder::keepalive` and
    /// `TcpListener::set_keepalive` is readable on the listener and inherited
    /// by accepted connections on Linux.
    #[test]
    fn tcp_listener_keepalive_inherited_by_accepted_stream() {
        test_executor!(async move {
            let ka = TcpKeepalive::new()
                .with_time(Duration::from_secs(35))
                .with_interval(Duration::from_secs(6))
                .with_retries(4);
            let listener = TcpListenerBuilder::new()
                .keepalive(Some(ka))
                .bind("127.0.0.1:0")
                .unwrap();
            assert_eq!(listener.keepalive().unwrap(), Some(ka));

            let addr = listener.local_addr().unwrap();
            let _client = TcpStream::connect(addr).await.unwrap();
            let accepted = listener.accept().await.unwrap();
            assert_eq!(accepted.keepalive().unwrap(), Some(ka));

            listener.set_keepalive(None).unwrap();
            assert_eq!(listener.keepalive().unwrap(), None);

            let bad = TcpListenerBuilder::new()
                .keepalive(Some(TcpKeepalive::new().with_retries(0)))
                .bind("127.0.0.1:0");
            assert!(bad.is_err());
        });
    }

    /// RFC 8305 §4 interleaving alternates opposite address families starting
    /// with the first address's family while preserving intra-family order.
    #[test]
    fn happy_eyeballs_interleaves_address_families() {
        let v6_a: SocketAddr = "[2001:db8::1]:80".parse().unwrap();
        let v6_b: SocketAddr = "[2001:db8::2]:80".parse().unwrap();
        let v6_c: SocketAddr = "[2001:db8::3]:80".parse().unwrap();
        let v4_a: SocketAddr = "192.0.2.1:80".parse().unwrap();
        let v4_b: SocketAddr = "192.0.2.2:80".parse().unwrap();

        assert_eq!(
            interleave_addresses(smallvec::smallvec![v6_a, v6_b, v6_c, v4_a, v4_b]).as_slice(),
            &[v6_a, v4_a, v6_b, v4_b, v6_c]
        );
        assert_eq!(
            interleave_addresses(smallvec::smallvec![v4_a, v4_b, v6_a]).as_slice(),
            &[v4_a, v6_a, v4_b]
        );
        assert_eq!(
            interleave_addresses(smallvec::smallvec![v4_a, v4_b]).as_slice(),
            &[v4_a, v4_b]
        );
        assert_eq!(
            interleave_addresses(smallvec::smallvec![v6_a]).as_slice(),
            &[v6_a]
        );
        assert!(interleave_addresses(SmallVec::new()).is_empty());

        assert_eq!(happy_eyeballs_stagger(None), Duration::from_millis(250));
        assert_eq!(
            happy_eyeballs_stagger(Some(Duration::from_secs(5))),
            Duration::from_millis(250)
        );
        assert_eq!(
            happy_eyeballs_stagger(Some(Duration::from_millis(200))),
            Duration::from_millis(100)
        );
        assert_eq!(
            happy_eyeballs_stagger(Some(Duration::from_millis(20))),
            Duration::from_millis(10)
        );
        assert_eq!(
            happy_eyeballs_stagger(Some(Duration::from_millis(10))),
            Duration::from_millis(5)
        );
        assert_eq!(
            happy_eyeballs_stagger(Some(Duration::from_millis(8))),
            Duration::from_millis(4)
        );
        assert_eq!(
            happy_eyeballs_stagger(Some(Duration::from_millis(4))),
            Duration::from_millis(2)
        );

        assert_eq!(
            happy_eyeballs_resolution_delay(None),
            Duration::from_millis(50)
        );
        assert_eq!(
            happy_eyeballs_resolution_delay(Some(Duration::from_millis(300))),
            Duration::from_millis(50)
        );
        assert_eq!(
            happy_eyeballs_resolution_delay(Some(Duration::from_millis(40))),
            Duration::from_millis(20)
        );

        let mut q = HappyEyeballsQueue::default();
        q.push(v4_a);
        q.push(v4_b);
        q.push(v6_a);
        q.push(v6_b);
        q.push(v6_a);
        let mut drained = Vec::new();
        while let Some(peeked) = q.peek_next() {
            let popped = q.pop_next();
            assert_eq!(popped, Some(peeked));
            drained.push(peeked);
        }
        assert_eq!(q.pop_next(), None);
        assert_eq!(drained, vec![v6_a, v4_a, v6_b, v4_b]);

        let mut late_v6 = HappyEyeballsQueue::default();
        late_v6.push(v4_a);
        late_v6.push(v4_b);
        assert_eq!(late_v6.peek_next(), Some(v4_a));
        assert_eq!(late_v6.pop_next(), Some(v4_a));
        late_v6.push(v6_a);
        late_v6.push(v6_b);
        assert_eq!(late_v6.peek_next(), Some(v6_a));
        assert_eq!(late_v6.pop_next(), Some(v6_a));
        assert_eq!(late_v6.peek_next(), Some(v4_b));
        assert_eq!(late_v6.pop_next(), Some(v4_b));
        assert_eq!(late_v6.peek_next(), Some(v6_b));
        assert_eq!(late_v6.pop_next(), Some(v6_b));
        assert_eq!(late_v6.peek_next(), None);
        assert_eq!(late_v6.pop_next(), None);

        let mut late_v4 = HappyEyeballsQueue::default();
        late_v4.push(v6_a);
        late_v4.push(v6_b);
        assert_eq!(late_v4.peek_next(), Some(v6_a));
        assert_eq!(late_v4.pop_next(), Some(v6_a));
        assert_eq!(late_v4.peek_next(), Some(v6_b));
        assert_eq!(late_v4.pop_next(), Some(v6_b));
        late_v4.push(v4_a);
        assert_eq!(late_v4.peek_next(), Some(v4_a));
        assert_eq!(late_v4.pop_next(), Some(v4_a));
        assert_eq!(late_v4.peek_next(), None);
        assert_eq!(late_v4.pop_next(), None);

        for code in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            assert!(
                is_resource_exhausted(&io::Error::from_raw_os_error(code)),
                "expected errno {code} to classify as resource exhausted"
            );
        }
        for code in [libc::EAFNOSUPPORT, libc::ECONNREFUSED, libc::EINVAL] {
            assert!(
                !is_resource_exhausted(&io::Error::from_raw_os_error(code)),
                "errno {code} must not classify as resource exhausted"
            );
        }

        assert!(validate_ttl(1).is_ok());
        assert!(validate_ttl(64).is_ok());
        assert!(validate_ttl(255).is_ok());
        for bad in [0, 256, 1000, u32::MAX] {
            let err = validate_ttl(bad).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for ttl={bad}"
            );
        }
    }

    /// Reserves an ephemeral loopback port on a bound, non-listening socket so
    /// connects fail immediately with `ECONNREFUSED` without a TOCTOU port
    /// reuse race while the returned socket remains alive.
    #[cfg(not(miri))]
    fn closed_loopback_addr() -> (Socket, SocketAddr) {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        sock.bind(&socket2::SockAddr::from(bind_addr)).unwrap();
        let addr = sock.local_addr().unwrap().as_socket().unwrap();
        (sock, addr)
    }

    /// Local loopback TCP blackhole backed by a `listen(0)` socket whose
    /// accept queue is saturated with unaccepted filler connections so
    /// subsequent connects genuinely hang in `SYN_SENT` on loopback with zero
    /// off-machine traffic.
    #[cfg(not(miri))]
    struct LoopbackBlackhole {
        listener: Socket,
        fillers: Vec<Socket>,
        addr: SocketAddr,
    }

    #[cfg(not(miri))]
    impl LoopbackBlackhole {
        fn new() -> Self {
            Self::bind_ip_port(std::net::Ipv4Addr::LOCALHOST, 0)
                .expect("failed to create loopback blackhole")
        }

        fn bind_ip_port(ip: std::net::Ipv4Addr, port: u16) -> io::Result<Self> {
            let listener = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
            let bind_addr = SocketAddr::from((ip, port));
            listener.bind(&socket2::SockAddr::from(bind_addr))?;
            listener.listen(0)?;
            let addr = listener.local_addr()?.as_socket().unwrap();
            let sock_addr = socket2::SockAddr::from(addr);
            let mut fillers = Vec::new();
            let mut saturated = false;
            for _ in 0..32 {
                let client = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
                client.set_nonblocking(true)?;
                let stayed_pending = match client.connect(&sock_addr) {
                    Ok(()) => false,
                    Err(err)
                        if err.kind() == io::ErrorKind::WouldBlock
                            || err.raw_os_error() == Some(libc::EINPROGRESS) =>
                    {
                        let mut pfd = libc::pollfd {
                            fd: client.as_raw_fd(),
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        let ready = loop {
                            let ret = unsafe { libc::poll(&mut pfd, 1, 15) };
                            if ret < 0
                                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                            {
                                continue;
                            }
                            break ret;
                        };
                        if ready == 0 {
                            true
                        } else if ready > 0 {
                            if let Some(so_err) = client.take_error()? {
                                return Err(so_err);
                            }
                            false
                        } else {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    Err(err) => return Err(err),
                };
                if stayed_pending {
                    saturated = true;
                    break;
                }
                fillers.push(client);
            }
            assert!(
                saturated,
                "failed to saturate loopback listener backlog at {addr}"
            );
            Ok(Self {
                listener,
                fillers,
                addr,
            })
        }

        /// Drains all queued filler connections from the listener's accept
        /// queue while preserving the exact process open-FD count (reclaiming
        /// the closed filler FD slots with `dup(0)`) so an already-pending
        /// client connect completes on its next Linux SYN retransmit even when
        /// zero spare FDs remain.
        fn release_backlog_preserving_fd_pressure(&mut self) -> Vec<OwnedFd> {
            self.listener
                .set_nonblocking(true)
                .expect("failed to set loopback listener non-blocking");
            let filler_count = self.fillers.len();
            assert!(
                filler_count > 0,
                "saturated loopback listener must hold at least one filler"
            );
            self.fillers.clear();
            loop {
                match self.listener.accept() {
                    Ok((conn, _)) => drop(conn),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => panic!("unexpected accept error draining blackhole backlog: {err}"),
                }
            }
            let mut placeholders = Vec::with_capacity(filler_count);
            for _ in 0..filler_count {
                let fd = unsafe { libc::dup(0) };
                assert!(fd >= 0, "dup(0) failed: {}", io::Error::last_os_error());
                placeholders.push(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            placeholders
        }

        fn addr(&self) -> SocketAddr {
            self.addr
        }

        fn ip(&self) -> std::net::Ipv4Addr {
            match self.addr {
                SocketAddr::V4(v4) => *v4.ip(),
                SocketAddr::V6(_) => unreachable!("LoopbackBlackhole binds IPv4"),
            }
        }

        fn port(&self) -> u16 {
            self.addr.port()
        }
    }

    /// Binds a live `TcpListener` on `127.0.0.1:0` and `blackhole_count`
    /// `LoopbackBlackhole` listeners plus `refused_count` bound non-listening
    /// sockets on distinct `127.0.0.x` loopback IPs sharing the listener's
    /// port, retrying on `EADDRINUSE` so parallel tests never collide.
    #[cfg(not(miri))]
    fn bind_live_with_loopback_peers(
        blackhole_count: usize,
        refused_count: usize,
    ) -> (
        TcpListener,
        Vec<LoopbackBlackhole>,
        Vec<(Socket, std::net::Ipv4Addr)>,
    ) {
        assert!(blackhole_count + refused_count <= 200);
        for _ in 0..32 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let mut blackholes = Vec::with_capacity(blackhole_count);
            let mut refused = Vec::with_capacity(refused_count);
            let mut conflict = false;
            for i in 0..blackhole_count {
                let ip = std::net::Ipv4Addr::new(127, 0, 0, (2 + i) as u8);
                match LoopbackBlackhole::bind_ip_port(ip, port) {
                    Ok(bh) => blackholes.push(bh),
                    Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                        conflict = true;
                        break;
                    }
                    Err(err) => panic!("failed to bind loopback blackhole {ip}:{port}: {err}"),
                }
            }
            if conflict {
                continue;
            }
            for i in 0..refused_count {
                let ip = std::net::Ipv4Addr::new(127, 0, 0, (2 + blackhole_count + i) as u8);
                let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
                match sock.bind(&socket2::SockAddr::from(SocketAddr::from((ip, port)))) {
                    Ok(()) => refused.push((sock, ip)),
                    Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                        conflict = true;
                        break;
                    }
                    Err(err) => panic!("failed to bind closed loopback socket {ip}:{port}: {err}"),
                }
            }
            if !conflict {
                return (listener, blackholes, refused);
            }
        }
        panic!("failed to reserve shared ephemeral port for loopback peers");
    }

    #[cfg(not(miri))]
    fn count_open_fds() -> usize {
        std::fs::read_dir("/proc/self/fd")
            .expect("failed to read /proc/self/fd")
            .count()
    }

    /// Multi-address connect immediately fails over past a refused address
    /// without waiting for the 250ms Happy Eyeballs stagger delay.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_fails_over_immediately_on_connection_refused() {
        test_executor!(async move {
            let (_closed_guard, refused) = closed_loopback_addr();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let live = listener.local_addr().unwrap();

            let start = Instant::now();
            let addrs: &[SocketAddr] = &[refused, live];
            let stream = TcpStream::connect(addrs).await.unwrap();
            let elapsed = start.elapsed();
            let _accepted = listener.accept().await.unwrap();

            assert_eq!(stream.peer_addr().unwrap(), live);
            assert!(
                elapsed < Duration::from_millis(200),
                "failover after ECONNREFUSED waited {elapsed:?} instead of retrying immediately"
            );
        });
    }

    /// Multi-address Happy Eyeballs races past a blackholed first address
    /// returned by a real local UDP DNS server and connects to the healthy
    /// fallback address once the stagger delay fires.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_happy_eyeballs_races_past_blackholed_address() {
        use hickory_proto::{
            op::{Message, OpCode, ResponseCode},
            rr::{rdata::A, RData, Record, RecordType},
        };
        use std::net::Ipv4Addr;

        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        let ex = LocalExecutorBuilder::default()
            .dns_config(
                crate::net::DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(2))
                    .use_hosts_file(false),
            )
            .make()
            .unwrap();
        ex.run(async move {
            let (listener, blackholes, _refused) = bind_live_with_loopback_peers(1, 0);
            let live = listener.local_addr().unwrap();
            let blackhole_ip = blackholes[0].ip();

            let udp = crate::net::UdpSocket::from(Socket::from(mock_udp));
            let dns_task = crate::spawn_local(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    let q = req.queries[0].clone();
                    let mut resp = Message::response(req.metadata.id, OpCode::Query);
                    resp.add_query(q.clone());
                    if q.query_type == RecordType::A {
                        resp.add_answer(Record::from_rdata(
                            q.name.clone(),
                            60,
                            RData::A(A(blackhole_ip)),
                        ));
                        resp.add_answer(Record::from_rdata(
                            q.name.clone(),
                            60,
                            RData::A(A(Ipv4Addr::LOCALHOST)),
                        ));
                    } else {
                        resp.metadata.response_code = ResponseCode::NoError;
                    }
                    let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                }
            });

            let (accepted, stream) = futures_lite::future::try_zip(
                listener.accept(),
                TcpStream::connect_timeout(
                    ("dualstack.test", live.port()),
                    Duration::from_millis(600),
                ),
            )
            .await
            .unwrap();
            drop(accepted);
            assert_eq!(stream.peer_addr().unwrap(), live);
            drop(blackholes);
            dns_task.cancel().await;
        });
    }

    /// When every resolved address fails with `ConnectionRefused` before the
    /// timeout expires, `connect_timeout` returns `ConnectionRefused`
    /// immediately rather than waiting for the timeout.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_all_failed_preserves_last_error() {
        test_executor!(async move {
            let (_g1, r1) = closed_loopback_addr();
            let (_g2, r2) = closed_loopback_addr();
            let start = Instant::now();
            let err = TcpStream::connect_timeout(&[r1, r2][..], Duration::from_secs(5))
                .await
                .unwrap_err();
            let io_err: io::Error = err.into();
            assert_eq!(io_err.kind(), io::ErrorKind::ConnectionRefused);
            assert!(start.elapsed() < Duration::from_secs(1));
        });
    }

    /// `connect_timeout` bounds slow/blackholed DNS resolution with
    /// `GlommioError::IoError(ETIMEDOUT)`, guards `Duration::MAX` without
    /// panicking, and rejects `Duration::ZERO` before touching DNS.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_timeout_bounds_dns_and_handles_edge_durations() {
        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        let ex = LocalExecutorBuilder::default()
            .dns_config(
                crate::net::DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(5))
                    .attempts(1)
                    .use_hosts_file(false),
            )
            .make()
            .unwrap();
        ex.run(async move {
            let udp = crate::net::UdpSocket::from(Socket::from(mock_udp));
            let dns_calls = Rc::new(Cell::new(0usize));
            let dns_task = crate::spawn_local({
                let dns_calls = Rc::clone(&dns_calls);
                async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        if udp.recv_from(&mut buf).await.is_err() {
                            break;
                        }
                        dns_calls.set(dns_calls.get() + 1);
                    }
                }
            });

            let zero_err = TcpStream::connect_timeout("zero.test:80", Duration::ZERO)
                .await
                .unwrap_err();
            let zero_io: io::Error = zero_err.into();
            assert_eq!(zero_io.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(dns_calls.get(), 0);

            let start = Instant::now();
            let err = TcpStream::connect_timeout("slowdns.test:80", Duration::from_millis(60))
                .await
                .unwrap_err();
            let elapsed = start.elapsed();
            match err {
                GlommioError::IoError(ref io_err) => {
                    assert_eq!(io_err.kind(), io::ErrorKind::TimedOut);
                    assert_eq!(io_err.raw_os_error(), Some(libc::ETIMEDOUT));
                }
                other => panic!("expected GlommioError::IoError(TimedOut), got {other:?}"),
            }
            assert!(
                elapsed < Duration::from_millis(300),
                "DNS timeout took {elapsed:?}"
            );
            assert!(dns_calls.get() >= 1);

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (_accepted, _stream) = futures_lite::future::try_zip(
                listener.accept(),
                TcpStream::connect_timeout(addr, Duration::MAX),
            )
            .await
            .unwrap();

            let mut expired_fut =
                Box::pin(TcpStream::connect_timeout(addr, Duration::from_millis(20)));
            assert!(futures_lite::future::poll_once(&mut expired_fut)
                .await
                .is_none());
            Timer::new(Duration::from_millis(45)).await;
            let expired_err = expired_fut.await.unwrap_err();
            match expired_err {
                GlommioError::IoError(ref io_err) => {
                    assert_eq!(io_err.kind(), io::ErrorKind::TimedOut);
                    assert_eq!(io_err.raw_os_error(), Some(libc::ETIMEDOUT));
                }
                other => panic!("expected TimedOut after expired deadline, got {other:?}"),
            }

            dns_task.cancel().await;
        });
    }

    /// `connect_timeout` shares a single deadline across delayed native DNS
    /// resolution and the subsequent connect attempt rather than restarting
    /// the full timeout after DNS completes.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_timeout_shares_total_budget_across_dns_and_connect() {
        use hickory_proto::{
            op::{Message, OpCode},
            rr::{rdata::A, RData, Record, RecordType},
        };

        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        let ex = LocalExecutorBuilder::default()
            .dns_config(
                crate::net::DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(2))
                    .use_hosts_file(false),
            )
            .make()
            .unwrap();
        ex.run(async move {
            let blackhole = LoopbackBlackhole::new();
            let blackhole_ip = blackhole.ip();
            let blackhole_port = blackhole.port();

            let udp = Rc::new(crate::net::UdpSocket::from(Socket::from(mock_udp)));
            let dns_replies = Rc::new(Cell::new(0usize));
            let dns_replied_at: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
            let dns_task = crate::spawn_local({
                let udp = Rc::clone(&udp);
                let dns_replies = Rc::clone(&dns_replies);
                let dns_replied_at = Rc::clone(&dns_replied_at);
                async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                            break;
                        };
                        let Ok(req) = Message::from_vec(&buf[..n]) else {
                            continue;
                        };
                        let udp_reply = Rc::clone(&udp);
                        let dns_replies = Rc::clone(&dns_replies);
                        let dns_replied_at = Rc::clone(&dns_replied_at);
                        crate::spawn_local(async move {
                            Timer::new(Duration::from_millis(120)).await;
                            let q = req.queries[0].clone();
                            let mut resp = Message::response(req.metadata.id, OpCode::Query);
                            resp.add_query(q.clone());
                            if q.query_type == RecordType::A {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(blackhole_ip)),
                                ));
                            }
                            if udp_reply.send_to(&resp.to_vec().unwrap(), peer).await.is_ok() {
                                dns_replies.set(dns_replies.get() + 1);
                                if q.query_type == RecordType::A {
                                    dns_replied_at.set(Some(Instant::now()));
                                }
                            }
                        })
                        .detach();
                    }
                }
            });

            let start = Instant::now();
            let err =
                TcpStream::connect_timeout(("budget.test", blackhole_port), Duration::from_millis(240))
                    .await
                    .unwrap_err();
            let finished = Instant::now();
            let elapsed = finished.saturating_duration_since(start);
            match err {
                GlommioError::IoError(ref io_err) => {
                    assert_eq!(io_err.kind(), io::ErrorKind::TimedOut);
                    assert_eq!(io_err.raw_os_error(), Some(libc::ETIMEDOUT));
                }
                other => panic!("expected TimedOut, got {other:?}"),
            }
            assert_eq!(
                dns_replies.get(),
                2,
                "expected both A and AAAA replies before connect phase timed out"
            );
            let replied_at = dns_replied_at
                .get()
                .expect("A record reply must have been sent before connect timed out");
            let post_dns = finished.saturating_duration_since(replied_at);
            assert!(
                post_dns >= Duration::from_millis(60) && post_dns < Duration::from_millis(195),
                "expected ~120ms remaining connect budget (not restarted 240ms), post_dns={post_dns:?}, elapsed={elapsed:?}"
            );
            assert!(
                elapsed >= Duration::from_millis(210) && elapsed < Duration::from_millis(310),
                "expected shared ~240ms total budget (not 360ms), elapsed={elapsed:?}"
            );
            drop(blackhole);
            dns_task.cancel().await;
        });
    }

    /// `TcpConnector` applies `nodelay`, `ttl` (both `IP_TTL` and
    /// `IPV6_UNICAST_HOPS`), `keepalive`, and `timeout` before connecting, is
    /// reusable across calls, and fails fast on invalid configuration (`ttl`
    /// outside `1..=255`, invalid keepalive) before touching DNS.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connector_applies_options_and_is_reusable() {
        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        let ex = LocalExecutorBuilder::default()
            .dns_config(
                crate::net::DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(2))
                    .use_hosts_file(false),
            )
            .make()
            .unwrap();
        ex.run(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let ka = TcpKeepalive::new()
                .with_time(Duration::from_secs(50))
                .with_interval(Duration::from_secs(12))
                .with_retries(3);

            let connector = TcpConnector::new()
                .timeout(Some(Duration::from_secs(5)))
                .nodelay(true)
                .ttl(77)
                .keepalive(Some(ka));

            for _ in 0..2 {
                let (_accepted, stream) =
                    futures_lite::future::try_zip(listener.accept(), connector.connect(addr))
                        .await
                        .unwrap();
                assert!(stream.nodelay().unwrap());
                assert_eq!(stream.ttl().unwrap(), 77);
                assert_eq!(stream.keepalive().unwrap(), Some(ka));
            }

            match TcpListener::bind("[::1]:0") {
                Ok(v6_listener) => {
                    let v6_addr = v6_listener.local_addr().unwrap();
                    let (_accepted, v6_stream) = futures_lite::future::try_zip(
                        v6_listener.accept(),
                        TcpConnector::new().ttl(55).connect(v6_addr),
                    )
                    .await
                    .unwrap();
                    let hops = get_sockopt_int(
                        v6_stream.as_fd(),
                        libc::IPPROTO_IPV6,
                        libc::IPV6_UNICAST_HOPS,
                    )
                    .unwrap();
                    assert_eq!(hops, 55);
                }
                Err(err)
                    if matches!(
                        err.raw_os_error(),
                        Some(libc::EADDRNOTAVAIL | libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT)
                    ) => {}
                Err(err) => panic!("unexpected IPv6 loopback bind error: {err:?}"),
            }

            let udp = crate::net::UdpSocket::from(Socket::from(mock_udp));
            let dns_calls = Rc::new(Cell::new(0usize));
            let dns_task = crate::spawn_local({
                let dns_calls = Rc::clone(&dns_calls);
                async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        if udp.recv_from(&mut buf).await.is_err() {
                            break;
                        }
                        dns_calls.set(dns_calls.get() + 1);
                    }
                }
            });

            let bad_ka = TcpConnector::new()
                .keepalive(Some(TcpKeepalive::new().with_retries(0)))
                .connect("never-resolved.test:80")
                .await
                .unwrap_err();
            let bad_io: io::Error = bad_ka.into();
            assert_eq!(bad_io.kind(), io::ErrorKind::InvalidInput);

            for bad_ttl_val in [0, 256, u32::MAX] {
                let bad_ttl = TcpConnector::new()
                    .ttl(bad_ttl_val)
                    .connect("never-resolved.test:80")
                    .await
                    .unwrap_err();
                let bad_ttl_io: io::Error = bad_ttl.into();
                assert_eq!(bad_ttl_io.kind(), io::ErrorKind::InvalidInput);
            }
            assert_eq!(dns_calls.get(), 0);
            dns_task.cancel().await;
        });
    }

    #[cfg(not(miri))]
    rusty_fork_test! {
        /// Dropping a multi-address Happy Eyeballs connect future while multiple
        /// attempts are in flight cancels every attempt cleanly without leaking
        /// file descriptors or racing `close(fd)` against `IORING_OP_CONNECT`.
        /// Forked so `/proc/self/fd` has zero cross-test noise.
        #[test]
        fn tcp_connect_happy_eyeballs_drop_cancels_cleanly_without_fd_leak() {
            test_executor!(async move {
                Timer::new(Duration::from_millis(2)).await;
                let bh_a = LoopbackBlackhole::new();
                let bh_b = LoopbackBlackhole::new();
                let addrs: &[SocketAddr] = &[bh_a.addr(), bh_b.addr()];
                let baseline_fds = count_open_fds();

                for _ in 0..8 {
                    let mut fut =
                        Box::pin(TcpStream::connect_timeout(addrs, Duration::from_secs(10)));
                    assert!(futures_lite::future::poll_once(&mut fut).await.is_none());
                    Timer::new(Duration::from_millis(5)).await;
                    drop(fut);
                }

                let mut multi_batch = Vec::with_capacity(4);
                for _ in 0..4 {
                    let mut fut =
                        Box::pin(TcpStream::connect_timeout(addrs, Duration::from_secs(10)));
                    assert!(futures_lite::future::poll_once(&mut fut).await.is_none());
                    multi_batch.push(fut);
                }
                Timer::new(Duration::from_millis(265)).await;
                for fut in &mut multi_batch {
                    assert!(futures_lite::future::poll_once(fut).await.is_none());
                }
                Timer::new(Duration::from_millis(5)).await;
                drop(multi_batch);

                let deadline = Instant::now() + Duration::from_secs(2);
                while count_open_fds() != baseline_fds && Instant::now() < deadline {
                    Timer::new(Duration::from_millis(5)).await;
                }
                assert_eq!(
                    count_open_fds(),
                    baseline_fds,
                    "Happy Eyeballs connect cancellation leaked FDs (baseline {baseline_fds})"
                );
                drop((bh_a, bh_b));
            });
        }
    }

    /// When a hostname resolves via parallel `AAAA` and `A` queries to an
    /// unavailable IPv6 loopback address ahead of a listening IPv4 loopback
    /// address, Happy Eyeballs connects over IPv4 cleanly.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_dual_stack_v6_failover_to_v4() {
        use hickory_proto::{
            op::{Message, OpCode},
            rr::{
                rdata::{A, AAAA},
                RData, Record, RecordType,
            },
        };
        use std::net::{Ipv4Addr, Ipv6Addr};

        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        let ex = LocalExecutorBuilder::default()
            .dns_config(
                crate::net::DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(2))
                    .use_hosts_file(false),
            )
            .make()
            .unwrap();
        ex.run(async move {
            let udp = crate::net::UdpSocket::from(Socket::from(mock_udp));
            let dns_task = crate::spawn_local(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    let q = req.queries[0].clone();
                    let mut resp = Message::response(req.metadata.id, OpCode::Query);
                    resp.add_query(q.clone());
                    match q.query_type {
                        RecordType::AAAA => {
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::AAAA(AAAA(Ipv6Addr::LOCALHOST)),
                            ));
                        }
                        RecordType::A => {
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::A(A(Ipv4Addr::LOCALHOST)),
                            ));
                        }
                        _ => {}
                    }
                    let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                }
            });

            let v4_listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let v4_live = v4_listener.local_addr().unwrap();

            let (_accepted, stream) = futures_lite::future::try_zip(
                v4_listener.accept(),
                TcpStream::connect(("dual-stack-v6-to-v4.test", v4_live.port())),
            )
            .await
            .unwrap();
            assert_eq!(stream.peer_addr().unwrap(), v4_live);
            dns_task.cancel().await;
        });
    }

    /// Eight blackholed addresses at the front of a slice do not starve the
    /// ninth live address: once `MAX_IN_FLIGHT_CONNECTS` is reached, the
    /// stagger timer stays armed and retires the oldest pending attempt to
    /// launch the live fallback (~2.0 s, not `TimedOut`).
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_happy_eyeballs_survives_eight_blackholes_slice() {
        test_executor!(async move {
            let blackholes: Vec<LoopbackBlackhole> = (0..MAX_IN_FLIGHT_CONNECTS)
                .map(|_| LoopbackBlackhole::new())
                .collect();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let live = listener.local_addr().unwrap();

            let mut addrs: Vec<SocketAddr> =
                blackholes.iter().map(LoopbackBlackhole::addr).collect();
            addrs.push(live);

            let start = Instant::now();
            let (_accepted, stream) = futures_lite::future::try_zip(
                listener.accept(),
                TcpStream::connect_timeout(addrs.as_slice(), Duration::from_secs(3)),
            )
            .await
            .unwrap();
            let elapsed = start.elapsed();
            assert_eq!(stream.peer_addr().unwrap(), live);
            assert!(
                elapsed >= Duration::from_millis(1800) && elapsed < Duration::from_millis(2900),
                "expected ~2.0s stagger across 8 blackholes before live connect, elapsed={elapsed:?}"
            );
            drop(blackholes);
        });
    }

    /// Incremental hostname resolution with eight blackholed `A` records
    /// followed by one live `A` record retires the oldest pending attempt when
    /// at `MAX_IN_FLIGHT_CONNECTS` and connects to the live listener (~2.0 s,
    /// not `TimedOut`).
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_happy_eyeballs_survives_eight_blackholes_incremental() {
        use hickory_proto::{
            op::{Message, OpCode},
            rr::{rdata::A, RData, Record, RecordType},
        };
        use std::net::Ipv4Addr;

        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        let ex = LocalExecutorBuilder::default()
            .dns_config(
                crate::net::DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(2))
                    .attempts(1)
                    .use_hosts_file(false),
            )
            .make()
            .unwrap();
        ex.run(async move {
            let (listener, blackholes, _refused) =
                bind_live_with_loopback_peers(MAX_IN_FLIGHT_CONNECTS, 0);
            let live = listener.local_addr().unwrap();
            let blackhole_ips: Vec<Ipv4Addr> =
                blackholes.iter().map(LoopbackBlackhole::ip).collect();

            let udp = crate::net::UdpSocket::from(Socket::from(mock_udp));
            let dns_task = crate::spawn_local(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    let q = req.queries[0].clone();
                    let mut resp = Message::response(req.metadata.id, OpCode::Query);
                    resp.add_query(q.clone());
                    if q.query_type == RecordType::A {
                        for &ip in &blackhole_ips {
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::A(A(ip)),
                            ));
                        }
                        resp.add_answer(Record::from_rdata(
                            q.name.clone(),
                            60,
                            RData::A(A(Ipv4Addr::LOCALHOST)),
                        ));
                    }
                    let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                }
            });

            let start = Instant::now();
            let (_accepted, stream) = futures_lite::future::try_zip(
                listener.accept(),
                TcpStream::connect_timeout(
                    ("eight-blackholes.test", live.port()),
                    Duration::from_secs(3),
                ),
            )
            .await
            .unwrap();
            let elapsed = start.elapsed();
            assert_eq!(stream.peer_addr().unwrap(), live);
            assert!(
                elapsed >= Duration::from_millis(1800) && elapsed < Duration::from_millis(2900),
                "expected ~2.0s incremental stagger across 8 blackholes, elapsed={elapsed:?}"
            );
            drop(blackholes);
            dns_task.cancel().await;
        });
    }

    /// Fast failures (`ECONNREFUSED`) immediately launch the next address even
    /// while an older blackholed attempt remains pending, connecting in ~250 ms
    /// (< 500 ms, not ~750 ms) for both slice and incremental hostname connects.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_fast_failover_with_pending_blackhole() {
        use hickory_proto::{
            op::{Message, OpCode},
            rr::{rdata::A, RData, Record, RecordType},
        };
        use std::net::Ipv4Addr;

        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        let ex = LocalExecutorBuilder::default()
            .dns_config(
                crate::net::DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(2))
                    .attempts(1)
                    .use_hosts_file(false),
            )
            .make()
            .unwrap();
        ex.run(async move {
            let (listener, blackholes, refused) = bind_live_with_loopback_peers(1, 2);
            let live = listener.local_addr().unwrap();
            let bh_addr = blackholes[0].addr();
            let bh_ip = blackholes[0].ip();
            let ref1_ip = refused[0].1;
            let ref2_ip = refused[1].1;
            let slice_addrs: &[SocketAddr] = &[
                bh_addr,
                SocketAddr::from((ref1_ip, live.port())),
                SocketAddr::from((ref2_ip, live.port())),
                live,
            ];

            let start = Instant::now();
            let (_accepted, stream) = futures_lite::future::try_zip(
                listener.accept(),
                TcpStream::connect_timeout(slice_addrs, Duration::from_secs(2)),
            )
            .await
            .unwrap();
            let slice_elapsed = start.elapsed();
            assert_eq!(stream.peer_addr().unwrap(), live);
            assert!(
                slice_elapsed < Duration::from_millis(500),
                "slice fast failover with pending blackhole took {slice_elapsed:?} (expected ~250ms, not ~750ms)"
            );

            let udp = crate::net::UdpSocket::from(Socket::from(mock_udp));
            let dns_task = crate::spawn_local(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    let q = req.queries[0].clone();
                    let mut resp = Message::response(req.metadata.id, OpCode::Query);
                    resp.add_query(q.clone());
                    if q.query_type == RecordType::A {
                        for ip in [bh_ip, ref1_ip, ref2_ip, Ipv4Addr::LOCALHOST] {
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::A(A(ip)),
                            ));
                        }
                    }
                    let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                }
            });

            let inc_start = Instant::now();
            let (_accepted2, stream2) = futures_lite::future::try_zip(
                listener.accept(),
                TcpStream::connect_timeout(("fast-failover.test", live.port()), Duration::from_secs(2)),
            )
            .await
            .unwrap();
            let inc_elapsed = inc_start.elapsed();
            assert_eq!(stream2.peer_addr().unwrap(), live);
            assert!(
                inc_elapsed < Duration::from_millis(500),
                "incremental fast failover with pending blackhole took {inc_elapsed:?} (expected ~250ms, not ~750ms)"
            );

            drop((blackholes, refused));
            dns_task.cancel().await;
        });
    }

    /// In `TcpConnector`, a `SERVFAIL` on one search candidate continues
    /// searching remaining candidates, while a candidate that resolves to an
    /// address whose connect fails returns that connect error immediately
    /// without probing subsequent search domains. If all candidates fail
    /// without resolving, the remembered DNS error (or `DnsError::NoRecords`)
    /// is returned.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_search_domain_continues_on_servfail_and_stops_on_connect_refused() {
        use crate::net::DnsError;
        use hickory_proto::{
            op::{Message, OpCode, ResponseCode},
            rr::{rdata::A, RData, Record, RecordType},
        };
        use std::net::Ipv4Addr;

        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        let ex = LocalExecutorBuilder::default()
            .dns_config(
                crate::net::DnsConfig::custom([mock_addr])
                    .search_domains(["a.test", "b.test"])
                    .ndots(1)
                    .timeout(Duration::from_secs(2))
                    .attempts(1)
                    .use_hosts_file(false)
                    .cache_capacity(0),
            )
            .make()
            .unwrap();
        ex.run(async move {
            let udp = crate::net::UdpSocket::from(Socket::from(mock_udp));
            let refused_b_queries = Rc::new(Cell::new(0usize));
            let dns_task = crate::spawn_local({
                let refused_b_queries = Rc::clone(&refused_b_queries);
                async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                            break;
                        };
                        let Ok(req) = Message::from_vec(&buf[..n]) else {
                            continue;
                        };
                        let q = req.queries[0].clone();
                        let qname = q.name.to_ascii().to_ascii_lowercase();
                        let mut resp = Message::response(req.metadata.id, OpCode::Query);
                        resp.add_query(q.clone());
                        match (qname.as_str(), q.query_type) {
                            ("host.a.test.", _) | ("allfail.a.test.", _) => {
                                resp.metadata.response_code = ResponseCode::ServFail;
                            }
                            ("host.b.test.", RecordType::A)
                            | ("refused.a.test.", RecordType::A) => {
                                resp.add_answer(Record::from_rdata(
                                    q.name,
                                    60,
                                    RData::A(A(Ipv4Addr::LOCALHOST)),
                                ));
                            }
                            ("host.b.test.", RecordType::AAAA)
                            | ("refused.a.test.", RecordType::AAAA) => {}
                            ("refused.b.test.", _) => {
                                refused_b_queries.set(refused_b_queries.get() + 1);
                                resp.add_answer(Record::from_rdata(
                                    q.name,
                                    60,
                                    RData::A(A(Ipv4Addr::LOCALHOST)),
                                ));
                            }
                            _ => {
                                resp.metadata.response_code = ResponseCode::NXDomain;
                            }
                        }
                        let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                }
            });

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let live = listener.local_addr().unwrap();
            let (_accepted, stream) = futures_lite::future::try_zip(
                listener.accept(),
                TcpStream::connect(("host", live.port())),
            )
            .await
            .unwrap();
            assert_eq!(stream.peer_addr().unwrap(), live);

            let (_closed_guard, closed) = closed_loopback_addr();
            let err = TcpStream::connect(("refused", closed.port()))
                .await
                .unwrap_err();
            let io_err: io::Error = err.into();
            assert_eq!(io_err.kind(), io::ErrorKind::ConnectionRefused);
            assert_eq!(
                refused_b_queries.get(),
                0,
                "must not search b.test after a.test resolved and connect failed"
            );

            let allfail_err: io::Error = TcpStream::connect(("allfail", 80))
                .await
                .unwrap_err()
                .into();
            assert_eq!(
                allfail_err
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::ServerFailure {
                    server: mock_addr,
                    rcode: u16::from(ResponseCode::ServFail),
                })
            );

            let nx_err: io::Error = TcpStream::connect(("missing", 80))
                .await
                .unwrap_err()
                .into();
            assert_eq!(
                nx_err.get_ref().and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::NoRecords)
            );

            dns_task.cancel().await;
        });
    }

    /// Verifies that boxing the multi-address Happy Eyeballs and hostname
    /// resolution paths keeps the single-address `TcpStream::connect` future
    /// compact on the stack.
    #[test]
    fn tcp_connect_future_size_stays_compact() {
        let addr: SocketAddr = "127.0.0.1:80".parse().unwrap();
        let connector = TcpConnector::new();
        let f_connect = TcpStream::connect(addr);
        let f_timeout = TcpStream::connect_timeout(addr, Duration::from_secs(1));
        let f_connector = connector.connect(addr);
        let f_str = TcpStream::connect("127.0.0.1:80");
        let sz_connect = std::mem::size_of_val(&f_connect);
        let sz_timeout = std::mem::size_of_val(&f_timeout);
        let sz_connector = std::mem::size_of_val(&f_connector);
        let sz_str = std::mem::size_of_val(&f_str);
        println!(
            "AFTER sizes: TcpStream::connect(SocketAddr)={sz_connect}, TcpStream::connect_timeout(SocketAddr)={sz_timeout}, TcpConnector::connect(SocketAddr)={sz_connector}, TcpStream::connect(&str)={sz_str}"
        );
        assert!(
            sz_connect <= 256,
            "TcpStream::connect(SocketAddr) future grew to {sz_connect} bytes"
        );
        assert!(
            sz_timeout <= 256,
            "TcpStream::connect_timeout(SocketAddr) future grew to {sz_timeout} bytes"
        );
        assert!(
            sz_connector <= 256,
            "TcpConnector::connect(SocketAddr) future grew to {sz_connector} bytes"
        );
    }

    /// Lowers the process's soft `RLIMIT_NOFILE` so that exactly `spare`
    /// lowest-numbered file descriptor slots remain available above the
    /// currently open descriptors.
    #[cfg(not(miri))]
    fn set_exact_spare_fds(spare: usize) {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        let new_cur = if spare == 0 {
            let probe = unsafe { libc::dup(0) };
            assert!(probe >= 0, "dup(0) failed: {}", io::Error::last_os_error());
            assert_eq!(unsafe { libc::close(probe) }, 0);
            probe as libc::rlim_t
        } else {
            let mut probes: Vec<OwnedFd> = Vec::with_capacity(spare);
            for _ in 0..spare {
                let fd = unsafe { libc::dup(0) };
                assert!(fd >= 0, "dup(0) failed: {}", io::Error::last_os_error());
                probes.push(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let max_fd = probes.iter().map(AsRawFd::as_raw_fd).max().unwrap();
            drop(probes);
            (max_fd + 1) as libc::rlim_t
        };
        assert!(
            new_cur <= limit.rlim_max,
            "requested RLIMIT_NOFILE {new_cur} exceeds hard limit {}",
            limit.rlim_max
        );
        assert_eq!(
            unsafe {
                libc::setrlimit(
                    libc::RLIMIT_NOFILE,
                    &libc::rlimit {
                        rlim_cur: new_cur,
                        rlim_max: limit.rlim_max,
                    },
                )
            },
            0
        );
    }

    #[cfg(not(miri))]
    rusty_fork_test! {
        /// With `RLIMIT_NOFILE` tightened to leave exactly 8 spare FDs above
        /// baseline, Happy Eyeballs over 8 loopback blackholes + 1 live
        /// listener evicts the oldest in-flight attempt, waits for its cancel
        /// CQE to close the evicted `OwnedFd`, and connects cleanly in ~2.0 s
        /// instead of timing out. With 0 spare FDs it fails immediately with
        /// `EMFILE`.
        #[test]
        fn tcp_connect_happy_eyeballs_under_tight_fd_pressure_and_zero_spare_fds() {
            test_executor!(async move {
                let blackholes: Vec<LoopbackBlackhole> = (0..MAX_IN_FLIGHT_CONNECTS)
                    .map(|_| LoopbackBlackhole::new())
                    .collect();
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let live = listener.local_addr().unwrap();

                let mut addrs: Vec<SocketAddr> =
                    blackholes.iter().map(LoopbackBlackhole::addr).collect();
                addrs.push(live);

                set_exact_spare_fds(MAX_IN_FLIGHT_CONNECTS);

                let start = Instant::now();
                let stream = TcpStream::connect_timeout(addrs.as_slice(), Duration::from_secs(4))
                    .await
                    .unwrap();
                let elapsed = start.elapsed();
                assert_eq!(stream.peer_addr().unwrap(), live);
                assert!(
                    elapsed >= Duration::from_millis(1800) && elapsed < Duration::from_millis(3800),
                    "expected ~2.0s connect under exact 8-FD budget, elapsed={elapsed:?}"
                );
                drop(stream);

                Timer::new(Duration::from_millis(20)).await;
                let accepted = listener.accept().await.unwrap();
                drop(accepted);

                set_exact_spare_fds(0);

                let zero_start = Instant::now();
                let err = TcpStream::connect_timeout(addrs.as_slice(), Duration::from_secs(4))
                    .await
                    .unwrap_err();
                let zero_elapsed = zero_start.elapsed();
                let io_err: io::Error = err.into();
                assert_eq!(
                    io_err.raw_os_error(),
                    Some(libc::EMFILE),
                    "expected EMFILE with 0 spare FDs, got {io_err:?}"
                );
                assert!(
                    zero_elapsed < Duration::from_millis(200),
                    "0-spare-FD connect must fail immediately with EMFILE, took {zero_elapsed:?}"
                );

                drop(blackholes);
            });
        }

        /// Incremental hostname Happy Eyeballs with 8 blackholed `A` records
        /// + 1 live `A` record also survives an exact 8-FD ceiling by evicting
        /// the oldest attempt and retrying after its cancel CQE retires.
        #[test]
        fn tcp_connect_incremental_happy_eyeballs_under_tight_fd_pressure() {
            use hickory_proto::{
                op::{Message, OpCode},
                rr::{rdata::A, RData, Record, RecordType},
            };
            use std::net::Ipv4Addr;

            let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let mock_addr = mock_udp.local_addr().unwrap();

            let ex = LocalExecutorBuilder::default()
                .dns_config(
                    crate::net::DnsConfig::custom([mock_addr])
                        .timeout(Duration::from_secs(2))
                        .attempts(1)
                        .use_hosts_file(false),
                )
                .make()
                .unwrap();
            ex.run(async move {
                let (listener, blackholes, _refused) =
                    bind_live_with_loopback_peers(MAX_IN_FLIGHT_CONNECTS, 0);
                let live = listener.local_addr().unwrap();
                let blackhole_ips: Vec<Ipv4Addr> =
                    blackholes.iter().map(LoopbackBlackhole::ip).collect();

                let udp = crate::net::UdpSocket::from(Socket::from(mock_udp));
                let dns_task = crate::spawn_local(async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                            break;
                        };
                        let Ok(req) = Message::from_vec(&buf[..n]) else {
                            continue;
                        };
                        let q = req.queries[0].clone();
                        let mut resp = Message::response(req.metadata.id, OpCode::Query);
                        resp.add_query(q.clone());
                        if q.query_type == RecordType::A {
                            for &ip in &blackhole_ips {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(ip)),
                                ));
                            }
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::A(A(Ipv4Addr::LOCALHOST)),
                            ));
                        }
                        let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                });

                set_exact_spare_fds(MAX_IN_FLIGHT_CONNECTS);

                let start = Instant::now();
                let stream = TcpStream::connect_timeout(
                    ("tight-fd-inc.test", live.port()),
                    Duration::from_secs(4),
                )
                .await
                .unwrap();
                let elapsed = start.elapsed();
                assert_eq!(stream.peer_addr().unwrap(), live);
                assert!(
                    elapsed >= Duration::from_millis(1800) && elapsed < Duration::from_millis(3800),
                    "expected ~2.0s incremental connect under exact 8-FD budget, elapsed={elapsed:?}"
                );
                drop(stream);
                drop(blackholes);
                dns_task.cancel().await;
            });
        }

        /// Under tight FD limits (1, 2, and 3 spare FDs), Happy Eyeballs must
        /// not evict a young in-flight attempt (`< MIN_FD_PRESSURE_EVICT_AGE`)
        /// when launching subsequent addresses hits `EMFILE`:
        /// - `[slow_live, bh1, bh2, bh3]` where `slow_live` accepts at 500 ms
        ///   so the pending client SYN completes on its ~1.0 s Linux SYN
        ///   retransmit succeeds in ~1.0–1.5 s instead of timing out at 4 s.
        /// - `[bh, live]` with 1 spare FD still evicts `bh` once it ages past
        ///   `MIN_FD_PRESSURE_EVICT_AGE` (~1.5 s) and connects to `live`.
        /// - External FD pressure draining the remaining spare FD after
        ///   launching `slow_live` does not cancel `slow_live` or fail with
        ///   `EMFILE` at 250 ms.
        #[test]
        fn tcp_connect_happy_eyeballs_preserves_young_slow_attempt_under_fd_pressure() {
            let mut orig_limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut orig_limit) },
                0
            );
            let restore_limit = move || {
                assert_eq!(
                    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &orig_limit) },
                    0
                );
            };

            test_executor!(async move {
                for spare_fds in [1usize, 2usize, 3usize] {
                    restore_limit();
                    let slow_live = Rc::new(RefCell::new(LoopbackBlackhole::new()));
                    let slow_addr = slow_live.borrow().addr();
                    let blackholes: Vec<LoopbackBlackhole> =
                        (0..3).map(|_| LoopbackBlackhole::new()).collect();
                    let mut addrs = Vec::with_capacity(4);
                    addrs.push(slow_addr);
                    addrs.extend(blackholes.iter().map(LoopbackBlackhole::addr));

                    set_exact_spare_fds(spare_fds);

                    let release_task = crate::spawn_local({
                        let slow_live = Rc::clone(&slow_live);
                        async move {
                            Timer::new(Duration::from_millis(500)).await;
                            slow_live
                                .borrow_mut()
                                .release_backlog_preserving_fd_pressure()
                        }
                    });

                    let start = Instant::now();
                    let stream =
                        TcpStream::connect_timeout(addrs.as_slice(), Duration::from_secs(4))
                            .await
                            .unwrap_or_else(|err| {
                                panic!(
                                    "slow_live with {spare_fds} spare FDs must succeed on SYN retransmit, got {err:?}"
                                )
                            });
                    let elapsed = start.elapsed();
                    assert_eq!(stream.peer_addr().unwrap(), slow_addr);
                    assert!(
                        elapsed >= Duration::from_millis(800)
                            && elapsed < Duration::from_millis(2500),
                        "expected ~1.0-1.5s SYN-retransmit connect with {spare_fds} spare FDs, elapsed={elapsed:?}"
                    );
                    drop(stream);
                    let placeholders = release_task.await;
                    drop(placeholders);
                    drop(blackholes);
                    drop(slow_live);
                    Timer::new(Duration::from_millis(20)).await;
                }

                restore_limit();
                let bh = LoopbackBlackhole::new();
                let live_listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let live_addr = live_listener.local_addr().unwrap();
                let bh_then_live = [bh.addr(), live_addr];

                set_exact_spare_fds(1);

                let start = Instant::now();
                let stream = TcpStream::connect_timeout(
                    bh_then_live.as_slice(),
                    Duration::from_secs(4),
                )
                .await
                .unwrap();
                let elapsed = start.elapsed();
                assert_eq!(stream.peer_addr().unwrap(), live_addr);
                assert!(
                    elapsed >= Duration::from_millis(1400)
                        && elapsed < Duration::from_millis(3500),
                    "expected [bh, live] with 1 spare FD to evict bh after ~1.5s and connect, elapsed={elapsed:?}"
                );
                drop(stream);
                restore_limit();
                let accepted = live_listener.accept().await.unwrap();
                drop(accepted);
                drop(bh);
                drop(live_listener);
                Timer::new(Duration::from_millis(20)).await;

                restore_limit();
                let ext_slow = Rc::new(RefCell::new(LoopbackBlackhole::new()));
                let ext_slow_addr = ext_slow.borrow().addr();
                let ext_bh = LoopbackBlackhole::new();
                let ext_addrs = [ext_slow_addr, ext_bh.addr()];

                set_exact_spare_fds(2);

                let ext_hog_task = crate::spawn_local(async move {
                    Timer::new(Duration::from_millis(50)).await;
                    let fd = unsafe { libc::dup(0) };
                    assert!(fd >= 0, "dup(0) failed: {}", io::Error::last_os_error());
                    let hog = unsafe { OwnedFd::from_raw_fd(fd) };
                    Timer::new(Duration::from_millis(1800)).await;
                    drop(hog);
                });
                let ext_release_task = crate::spawn_local({
                    let ext_slow = Rc::clone(&ext_slow);
                    async move {
                        Timer::new(Duration::from_millis(500)).await;
                        ext_slow
                            .borrow_mut()
                            .release_backlog_preserving_fd_pressure()
                    }
                });

                let start = Instant::now();
                let stream = TcpStream::connect_timeout(
                    ext_addrs.as_slice(),
                    Duration::from_secs(4),
                )
                .await
                .unwrap_or_else(|err| {
                    panic!(
                        "external FD pressure must not cancel young slow attempt with EMFILE, got {err:?}"
                    )
                });
                let elapsed = start.elapsed();
                assert_eq!(stream.peer_addr().unwrap(), ext_slow_addr);
                assert!(
                    elapsed >= Duration::from_millis(800)
                        && elapsed < Duration::from_millis(2500),
                    "expected external-pressure slow attempt to succeed in ~1.0-1.5s, elapsed={elapsed:?}"
                );
                drop(stream);
                let placeholders = ext_release_task.await;
                drop(placeholders);
                ext_hog_task.cancel().await;
                restore_limit();
                drop(ext_bh);
                drop(ext_slow);
            });
        }

        /// Incremental hostname Happy Eyeballs also preserves a young live
        /// first attempt (`[slow_live, bh1, bh2, bh3]`) under 1 spare FD so it
        /// completes on its ~1.0 s Linux SYN retransmit instead of evicting
        /// the live attempt at 250 ms.
        #[test]
        fn tcp_connect_incremental_happy_eyeballs_preserves_young_slow_attempt_under_fd_pressure() {
            use hickory_proto::{
                op::{Message, OpCode},
                rr::{
                    rdata::{A, SOA},
                    Name, RData, Record, RecordType,
                },
            };
            use std::net::Ipv4Addr;

            let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let mock_addr = mock_udp.local_addr().unwrap();

            let ex = LocalExecutorBuilder::default()
                .dns_config(
                    crate::net::DnsConfig::custom([mock_addr])
                        .timeout(Duration::from_secs(2))
                        .attempts(1)
                        .use_hosts_file(false),
                )
                .make()
                .unwrap();
            ex.run(async move {
                let (_live_anchor, mut peers, _refused) = bind_live_with_loopback_peers(4, 0);
                let port = _live_anchor.local_addr().unwrap().port();
                let slow_live = Rc::new(RefCell::new(peers.remove(0)));
                let slow_addr = slow_live.borrow().addr();
                let mut answer_ips: Vec<Ipv4Addr> = Vec::with_capacity(4);
                answer_ips.push(slow_live.borrow().ip());
                answer_ips.extend(peers.iter().map(LoopbackBlackhole::ip));

                let udp = crate::net::UdpSocket::from(Socket::from(mock_udp));
                let dns_task = crate::spawn_local(async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                            break;
                        };
                        let Ok(req) = Message::from_vec(&buf[..n]) else {
                            continue;
                        };
                        let q = req.queries[0].clone();
                        let mut resp = Message::response(req.metadata.id, OpCode::Query);
                        resp.add_query(q.clone());
                        if q.query_type == RecordType::A {
                            for &ip in &answer_ips {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(ip)),
                                ));
                            }
                        } else {
                            resp.add_authority(Record::from_rdata(
                                Name::from_ascii("test.").unwrap(),
                                60,
                                RData::SOA(SOA::new(
                                    Name::from_ascii("ns.test.").unwrap(),
                                    Name::from_ascii("hostmaster.test.").unwrap(),
                                    1,
                                    60,
                                    60,
                                    60,
                                    60,
                                )),
                            ));
                        }
                        let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                });

                let warmed: Vec<SocketAddr> = crate::net::lookup_host(("young-slow.test", port))
                    .await
                    .unwrap()
                    .collect();
                assert_eq!(warmed.len(), 4);
                assert_eq!(warmed[0], slow_addr);

                set_exact_spare_fds(1);

                let release_task = crate::spawn_local({
                    let slow_live = Rc::clone(&slow_live);
                    async move {
                        Timer::new(Duration::from_millis(500)).await;
                        slow_live
                            .borrow_mut()
                            .release_backlog_preserving_fd_pressure()
                    }
                });

                let start = Instant::now();
                let stream = TcpStream::connect_timeout(
                    ("young-slow.test", port),
                    Duration::from_secs(4),
                )
                .await
                .unwrap();
                let elapsed = start.elapsed();
                assert_eq!(stream.peer_addr().unwrap(), slow_addr);
                assert!(
                    elapsed >= Duration::from_millis(800)
                        && elapsed < Duration::from_millis(2500),
                    "expected ~1.0-1.5s incremental connect on SYN retransmit, elapsed={elapsed:?}"
                );
                drop(stream);
                let placeholders = release_task.await;
                drop(placeholders);
                drop(peers);
                drop(slow_live);
                dns_task.cancel().await;
            });
        }
    }

    /// Both `connect_happy_eyeballs` and `connect_candidate_incremental` check
    /// the total deadline at the top of `poll_fn` before harvesting a ready
    /// connect completion, matching `SingleTimed`.
    #[cfg(not(miri))]
    #[test]
    fn tcp_connect_race_loops_enforce_total_deadline_first() {
        use hickory_proto::{
            op::{Message, OpCode},
            rr::{rdata::A, RData, Record, RecordType},
        };
        use std::net::Ipv4Addr;

        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        let ex = LocalExecutorBuilder::default()
            .dns_config(
                crate::net::DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(2))
                    .attempts(1)
                    .use_hosts_file(false),
            )
            .make()
            .unwrap();
        ex.run(async move {
            let listener1 = TcpListener::bind("127.0.0.1:0").unwrap();
            let live1 = listener1.local_addr().unwrap();
            let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
            let live2 = listener2.local_addr().unwrap();
            let slice: &[SocketAddr] = &[live1, live2];

            let mut slice_fut =
                Box::pin(TcpStream::connect_timeout(slice, Duration::from_millis(25)));
            assert!(futures_lite::future::poll_once(&mut slice_fut)
                .await
                .is_none());
            Timer::new(Duration::from_millis(50)).await;
            let slice_err: io::Error = slice_fut.await.unwrap_err().into();
            assert_eq!(slice_err.kind(), io::ErrorKind::TimedOut);
            assert_eq!(slice_err.raw_os_error(), Some(libc::ETIMEDOUT));

            let udp = crate::net::UdpSocket::from(Socket::from(mock_udp));
            let dns_task = crate::spawn_local(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    let q = req.queries[0].clone();
                    let mut resp = Message::response(req.metadata.id, OpCode::Query);
                    resp.add_query(q.clone());
                    if q.query_type == RecordType::A {
                        resp.add_answer(Record::from_rdata(
                            q.name.clone(),
                            60,
                            RData::A(A(Ipv4Addr::LOCALHOST)),
                        ));
                    }
                    let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                }
            });

            let mut inc_fut = Box::pin(TcpStream::connect_timeout(
                ("deadline-first.test", live1.port()),
                Duration::from_millis(25),
            ));
            assert!(futures_lite::future::poll_once(&mut inc_fut)
                .await
                .is_none());
            Timer::new(Duration::from_millis(50)).await;
            let inc_err: io::Error = inc_fut.await.unwrap_err().into();
            assert_eq!(inc_err.kind(), io::ErrorKind::TimedOut);
            assert_eq!(inc_err.raw_os_error(), Some(libc::ETIMEDOUT));

            dns_task.cancel().await;
        });
    }
}
