//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use super::{
    datagram::{GlommioDatagram, SendToStart},
    dns::{self, ConnectTarget, SingleOrMany},
    empty_addr_error, ToSocketAddrs as AsyncToSocketAddrs,
};
use crate::{sys::Source, GlommioError, Result};
use futures_lite::ready;
use nix::sys::socket::{SockaddrLike, SockaddrStorage};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    cell::Cell,
    future::Future,
    io,
    net::{
        self, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6,
        ToSocketAddrs as StdToSocketAddrs,
    },
    os::{
        fd::{AsFd, BorrowedFd},
        unix::io::{AsRawFd, FromRawFd, RawFd},
    },
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

#[derive(Debug)]
/// An Udp Socket.
pub struct UdpSocket {
    socket: GlommioDatagram<net::UdpSocket>,
    /// Set once the socket is known to be connected, so `recv` and `peek`
    /// stop asking the kernel. A failed `connect` to a non-zero port leaves
    /// the previous peer in place, so this stays set on error. Any polled
    /// `connect` attempt to port 0 conservatively clears this flag before
    /// submitting the operation, clears it again on drop if cancelled
    /// mid-flight, and unconditionally writes `false` on `Ok(_)` completion
    /// (closing the race where a sibling `recv`/`peek` calls `getpeername`
    /// while the port-0 `connect` is in flight and re-sets `connected = true`),
    /// while a non-zero `Ok(_)` completion sets `true` only if `connect_gen`
    /// still matches its submission generation (so an earlier stale `connect`
    /// collected out of order cannot restore `connected = true` after a later
    /// port-0 `connect`), since clearing the remote port makes `getpeername`
    /// report `ENOTCONN` (even though Linux may retain the remote IP receive
    /// filter); if a port-0 `connect` fails or is cancelled without clearing
    /// the prior peer port, the next `recv` or `peek` re-checks `getpeername`
    /// once and restores it. An unconnected answer is not kept, since the
    /// socket may be connected later through its descriptor. A disconnect made
    /// directly through the raw descriptor (`connect` with `AF_UNSPEC`) is not
    /// seen: `recv` then takes datagrams from any sender.
    connected: Cell<bool>,
    /// Monotonic generation counter incremented whenever a `connect` attempt
    /// is submitted to the reactor, preventing a stale non-zero `connect`
    /// completion from restoring `connected = true` after a newer `connect`
    /// attempt has started.
    connect_gen: Cell<u64>,
}

impl From<socket2::Socket> for UdpSocket {
    fn from(socket: socket2::Socket) -> UdpSocket {
        Self {
            socket: GlommioDatagram::<net::UdpSocket>::from(socket),
            connected: Cell::new(false),
            connect_gen: Cell::new(0),
        }
    }
}

impl AsRawFd for UdpSocket {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}

impl AsFd for UdpSocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.socket.as_fd()
    }
}

impl FromRawFd for UdpSocket {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
        let socket = socket2::Socket::from_raw_fd(fd);
        UdpSocket::from(socket)
    }
}

fn sockaddr_storage_to_std(addr: SockaddrStorage) -> Option<SocketAddr> {
    match addr.family() {
        Some(nix::sys::socket::AddressFamily::Inet) => addr
            .as_sockaddr_in()
            .map(|x| SocketAddr::V4(SocketAddrV4::new(x.ip(), x.port()))),
        Some(nix::sys::socket::AddressFamily::Inet6) => addr.as_sockaddr_in6().map(|x| {
            SocketAddr::V6(SocketAddrV6::new(
                x.ip(),
                x.port(),
                x.flowinfo(),
                x.scope_id(),
            ))
        }),
        _ => None,
    }
}

/// Binds `sk` to `addr` with `SO_REUSEPORT` set, so other executors can bind
/// the same address, without letting a request for any port land on a taken
/// one.
///
/// The kernel's search for a free UDP port counts a port held by another
/// `SO_REUSEPORT` socket of the same user as free, when the searching socket
/// has the option set as well. Two sockets bound to port 0 can then share a
/// port, and a datagram meant for one is delivered to the other. So a bind to
/// port 0 sets the option only once the port is chosen.
fn bind_shared(sk: &Socket, addr: &socket2::SockAddr) -> io::Result<()> {
    if addr.as_socket().is_some_and(|addr| addr.port() == 0) {
        sk.bind(addr)?;
        sk.set_reuse_port(true)
    } else {
        sk.set_reuse_port(true)?;
        sk.bind(addr)
    }
}

fn empty_send_to_addr_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "no addresses to send data to")
}

/// Guard that clears [`UdpSocket::connected`] when dropped, ensuring a
/// cancelled or failed port-0 `connect` inside [`UdpSocket::connect_addrs`]
/// clears `connected` even if a concurrent sibling `recv` or `peek` re-set it
/// via `getpeername` before the kernel processed the port-0 connect.
struct ClearConnectedOnDrop<'a>(&'a Cell<bool>);

impl Drop for ClearConnectedOnDrop<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

enum UdpConnectFuture<'a> {
    ImmediateErr(Option<Box<GlommioError<()>>>),
    Single {
        socket: &'a UdpSocket,
        source: Source,
        attempt_gen: u64,
        port_nonzero: bool,
    },
    Boxed(Pin<Box<dyn Future<Output = Result<()>> + 'a>>),
    Done,
}

impl Drop for UdpConnectFuture<'_> {
    fn drop(&mut self) {
        if let Self::Single {
            socket,
            port_nonzero: false,
            ..
        } = self
        {
            socket.connected.set(false);
        }
    }
}

impl Future for UdpConnectFuture<'_> {
    type Output = Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let res = match &mut *self {
            Self::ImmediateErr(err) => Err(*err
                .take()
                .expect("UdpConnectFuture polled after completion")),
            Self::Single {
                socket,
                source,
                attempt_gen,
                port_nonzero,
            } => match ready!(source.poll_collect_rw(cx)) {
                Ok(_) => {
                    socket.finish_connect_ok(*port_nonzero, *attempt_gen);
                    Ok(())
                }
                Err(err) => Err(err.into()),
            },
            Self::Boxed(fut) => ready!(fut.as_mut().poll(cx)),
            Self::Done => panic!("UdpConnectFuture polled after completion"),
        };
        *self = Self::Done;
        Poll::Ready(res)
    }
}

enum UdpSendToFuture<'a> {
    ImmediateOk(Option<usize>),
    ImmediateErr(Option<Box<GlommioError<()>>>),
    YieldThenSend {
        socket: &'a UdpSocket,
        buf: &'a [u8],
        addr: SocketAddr,
        yielded: bool,
    },
    Ring {
        socket: &'a UdpSocket,
        source: Source,
    },
    Boxed(Pin<Box<dyn Future<Output = Result<usize>> + 'a>>),
    Done,
}

impl UdpSendToFuture<'_> {
    fn immediate_err(err: GlommioError<()>) -> Self {
        Self::ImmediateErr(Some(Box::new(err)))
    }
}

impl Future for UdpSendToFuture<'_> {
    type Output = Result<usize>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            match &mut *self {
                Self::ImmediateOk(n) => {
                    let n = n.take().expect("UdpSendToFuture polled after completion");
                    *self = Self::Done;
                    return Poll::Ready(Ok(n));
                }
                Self::ImmediateErr(err) => {
                    let err = *err.take().expect("UdpSendToFuture polled after completion");
                    *self = Self::Done;
                    return Poll::Ready(Err(err));
                }
                Self::YieldThenSend {
                    socket,
                    buf,
                    addr,
                    yielded,
                } => {
                    if !*yielded && crate::executor::try_mark_yield_if_needed() {
                        socket.socket.tx_consecutive.set(false);
                        *yielded = true;
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                    let socket = *socket;
                    let buf = *buf;
                    let addr = *addr;
                    match socket
                        .socket
                        .start_send_to(buf, SockaddrStorage::from(addr))
                    {
                        SendToStart::Ready(res) => {
                            socket.socket.tx_consecutive.set(true);
                            *self = Self::Done;
                            return Poll::Ready(res.map_err(Into::into));
                        }
                        SendToStart::Pending(source) => {
                            socket.socket.tx_consecutive.set(false);
                            *self = Self::Ring { socket, source };
                        }
                    }
                }
                Self::Ring { socket, source } => match ready!(source.poll_collect_rw(cx)) {
                    Ok(ret) => {
                        socket.socket.tx_yolo.set(true);
                        *self = Self::Done;
                        return Poll::Ready(Ok(ret));
                    }
                    Err(err) => {
                        *self = Self::Done;
                        return Poll::Ready(Err(err.into()));
                    }
                },
                Self::Boxed(fut) => return fut.as_mut().poll(cx),
                Self::Done => panic!("UdpSendToFuture polled after completion"),
            }
        }
    }
}

impl UdpSocket {
    /// Creates a UDP socket bound to the specified address.
    ///
    /// Binding with port number 0 will request an available port from the OS.
    ///
    /// If `addr` yields multiple addresses, `bind` will be attempted with each
    /// of the addresses until one succeeds and returns the bound socket. If
    /// none of the addresses succeed in creating a socket, the error returned
    /// from the last attempt (the last address) is returned. If `addr` yields
    /// no addresses, an [`io::ErrorKind::InvalidInput`] error is returned.
    ///
    /// This sets the `SO_REUSEPORT` option on the socket, so if the
    /// OS-provided load balancing is enough, it is possible to just bind to
    /// the same address from multiple executors.
    ///
    /// Note that `bind` takes [`std::net::ToSocketAddrs`] (not
    /// [`crate::net::ToSocketAddrs`]) and resolves non-literal hostnames
    /// synchronously through glibc on the executor thread; pass a parsed
    /// [`SocketAddr`] or IP literal to avoid blocking.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{net::UdpSocket, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = UdpSocket::bind("127.0.0.1:8000").unwrap();
    ///     println!("Listening on {}", listener.local_addr().unwrap());
    /// });
    /// ```
    pub fn bind<A: StdToSocketAddrs>(addr: A) -> Result<UdpSocket> {
        let addrs = addr.to_socket_addrs()?;
        let mut last_err = None;
        for addr in addrs {
            match Self::bind_one(addr) {
                Ok(socket) => return Ok(socket),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(empty_addr_error).into())
    }

    fn bind_one(addr: SocketAddr) -> io::Result<UdpSocket> {
        let domain = if addr.is_ipv6() {
            Domain::IPV6
        } else {
            Domain::IPV4
        };
        let sk = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        bind_shared(&sk, &socket2::SockAddr::from(addr))?;
        Ok(Self::from(sk))
    }

    /// Connects this UDP socket to a remote address, allowing the [`send`] and
    /// [`recv`] methods to be used to send data and also applies filters to
    /// only receive data from the specified address.
    ///
    /// Address resolution uses [`crate::net::ToSocketAddrs`]: IP literals,
    /// typed addresses, address slices, and RFC 6761 `localhost` /
    /// `*.localhost` names resolve synchronously without I/O, while other
    /// hostnames are resolved natively on the executor's `io_uring` reactor
    /// (using its configured [`DnsConfig`](crate::net::DnsConfig)).
    ///
    /// If `addr` yields multiple addresses, connect will be attempted
    /// sequentially with each of the addresses until the underlying OS
    /// function returns no error. Note that usually, a successful connect
    /// call does not specify that there is a remote server listening on the
    /// port; rather, such an error would only be detected after the first
    /// send. If the OS returns an error for each of the specified addresses,
    /// the error returned from the last connection attempt (the last address)
    /// is returned. If `addr` yields no addresses, an
    /// [`io::ErrorKind::InvalidInput`] error is returned.
    ///
    /// Connecting to port `0` clears the remote port on Linux so
    /// [`peer_addr`](UdpSocket::peer_addr), [`recv`], and
    /// [`peek`](UdpSocket::peek) fail with `ENOTCONN` until the socket is
    /// connected to a non-zero port again; however, on Linux the kernel may
    /// retain the remote IP address as a receive filter on the socket (only a
    /// raw `connect` with `AF_UNSPEC` dissolves the remote IP association
    /// completely).
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{net::UdpSocket, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     receiver
    ///         .connect(sender.local_addr().unwrap())
    ///         .await
    ///         .unwrap();
    ///     sender
    ///         .connect(receiver.local_addr().unwrap())
    ///         .await
    ///         .unwrap();
    /// });
    /// ```
    ///
    /// [`send`]: UdpSocket::send
    /// [`recv`]: UdpSocket::recv
    pub async fn connect<A: AsyncToSocketAddrs>(&self, addr: A) -> Result<()> {
        let fut = self.prepare_connect(addr);
        fut.await
    }

    fn prepare_connect<A: AsyncToSocketAddrs>(&self, addr: A) -> UdpConnectFuture<'_> {
        let target = dns::resolve_addrs(&addr).into_connect_target();
        drop(addr);

        match target {
            ConnectTarget::Ready(res) => {
                let resolved = match res {
                    Ok(resolved) => resolved,
                    Err(err) => {
                        return UdpConnectFuture::ImmediateErr(Some(Box::new(err.into())));
                    }
                };
                match resolved.into_single_or_many() {
                    SingleOrMany::Empty => {
                        UdpConnectFuture::ImmediateErr(Some(Box::new(empty_addr_error().into())))
                    }
                    SingleOrMany::One(addr) => {
                        let (source, attempt_gen) = self.start_connect_source(addr);
                        UdpConnectFuture::Single {
                            socket: self,
                            source,
                            attempt_gen,
                            port_nonzero: addr.port() != 0,
                        }
                    }
                    SingleOrMany::Many(addrs) => {
                        UdpConnectFuture::Boxed(Box::pin(self.connect_addrs(addrs)))
                    }
                }
            }
            ConnectTarget::Hostname { host, port } => {
                UdpConnectFuture::Boxed(Box::pin(self.connect_hostname(host, port)))
            }
        }
    }

    fn start_connect_source(&self, addr: SocketAddr) -> (Source, u64) {
        let attempt_gen = self.connect_gen.get().wrapping_add(1);
        self.connect_gen.set(attempt_gen);
        if addr.port() == 0 {
            self.connected.set(false);
        }
        let reactor = self.socket.reactor.upgrade().unwrap();
        let source = reactor.connect(self.socket.as_raw_fd(), SockaddrStorage::from(addr));
        (source, attempt_gen)
    }

    fn finish_connect_ok(&self, port_nonzero: bool, attempt_gen: u64) {
        if !port_nonzero {
            self.connected.set(false);
        } else if self.connect_gen.get() == attempt_gen {
            self.connected.set(true);
        }
    }

    async fn connect_addrs(&self, addrs: impl IntoIterator<Item = SocketAddr>) -> Result<()> {
        let mut last_err = None;
        for addr in addrs {
            let (source, attempt_gen) = self.start_connect_source(addr);
            let _clear_on_drop = if addr.port() == 0 {
                Some(ClearConnectedOnDrop(&self.connected))
            } else {
                None
            };
            match source.collect_rw().await {
                Ok(_) => {
                    drop(_clear_on_drop);
                    self.finish_connect_ok(addr.port() != 0, attempt_gen);
                    return Ok(());
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(empty_addr_error).into())
    }

    async fn connect_hostname(&self, host: String, port: u16) -> Result<()> {
        let resolved = dns::resolve_hostname_async(host, port).await?;
        self.connect_addrs(resolved).await
    }

    /// Stores a receive buffer size that nothing reads.
    ///
    /// Every receive is sized by the buffer handed to it: [`recv`],
    /// [`recv_from`], [`peek`] and [`peek_from`] read at most `buf.len()`
    /// bytes, whatever was set here. Size that buffer instead.
    ///
    /// [`recv`]: UdpSocket::recv
    /// [`recv_from`]: UdpSocket::recv_from
    /// [`peek`]: UdpSocket::peek
    /// [`peek_from`]: UdpSocket::peek_from
    #[deprecated(
        since = "0.12.1",
        note = "has no effect: receives are sized by the buffer passed to recv, recv_from, peek \
                and peek_from"
    )]
    pub fn set_buffer_size(&mut self, buffer_size: usize) {
        self.socket.rx_buf_size = buffer_size;
    }

    /// Returns the value last given to [`set_buffer_size`], which nothing on
    /// the receive path reads.
    ///
    /// [`set_buffer_size`]: UdpSocket::set_buffer_size
    #[deprecated(
        since = "0.12.1",
        note = "has no effect: receives are sized by the buffer passed to recv, recv_from, peek \
                and peek_from"
    )]
    pub fn buffer_size(&mut self) -> usize {
        self.socket.rx_buf_size
    }

    /// Gets the value of the `SO_BROADCAST` option for this socket.
    ///
    /// For more information about this option, see
    /// [`UdpSocket::set_broadcast`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_broadcast(false).expect("set_broadcast call failed");
    /// assert_eq!(s.broadcast().unwrap(), false);
    /// # })
    /// ```
    pub fn broadcast(&self) -> Result<bool> {
        Ok(self.socket.socket.broadcast()?)
    }

    /// Sets the value of the `SO_BROADCAST` option for this socket.
    ///
    /// When enabled, this socket is allowed to send packets to a broadcast
    /// address.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_broadcast(false).expect("set_broadcast call failed");
    /// # })
    /// ```
    pub fn set_broadcast(&self, broadcast: bool) -> Result<()> {
        Ok(self.socket.socket.set_broadcast(broadcast)?)
    }

    /// Executes an operation of the `IP_ADD_MEMBERSHIP` type.
    ///
    /// This function specifies a new multicast group for this socket to join.
    /// The address must be a valid multicast address, and `interface` is the
    /// address of the local interface with which the system should join the
    /// multicast group. If it's equal to `INADDR_ANY` then an appropriate
    /// interface is chosen by the system.
    pub fn join_multicast_v4(&self, multiaddr: &Ipv4Addr, interface: &Ipv4Addr) -> Result<()> {
        Ok(self.socket.socket.join_multicast_v4(multiaddr, interface)?)
    }

    /// Executes an operation of the `IPV6_ADD_MEMBERSHIP` type.
    ///
    /// This function specifies a new multicast group for this socket to join.
    /// The address must be a valid multicast address, and `interface` is the
    /// index of the interface to join/leave (or 0 to indicate any interface).
    pub fn join_multicast_v6(&self, multiaddr: &Ipv6Addr, interface: u32) -> Result<()> {
        Ok(self.socket.socket.join_multicast_v6(multiaddr, interface)?)
    }

    /// Executes an operation of the `IP_DROP_MEMBERSHIP` type.
    ///
    /// For more information about this option, see
    /// [`UdpSocket::join_multicast_v4`].
    pub fn leave_multicast_v4(&self, multiaddr: &Ipv4Addr, interface: &Ipv4Addr) -> Result<()> {
        Ok(self
            .socket
            .socket
            .leave_multicast_v4(multiaddr, interface)?)
    }

    /// Executes an operation of the `IPV6_DROP_MEMBERSHIP` type.
    ///
    /// For more information about this option, see
    /// [`UdpSocket::join_multicast_v6`].
    pub fn leave_multicast_v6(&self, multiaddr: &Ipv6Addr, interface: u32) -> Result<()> {
        Ok(self
            .socket
            .socket
            .leave_multicast_v6(multiaddr, interface)?)
    }

    /// Gets the value of the `IP_MULTICAST_LOOP` option for this socket.
    ///
    /// For more information about this option, see
    /// [`UdpSocket::set_multicast_loop_v4`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_multicast_loop_v4(false)
    ///     .expect("set_multicast_loop_v4 call failed");
    /// assert_eq!(s.multicast_loop_v4().unwrap(), false);
    /// # })
    /// ```
    pub fn multicast_loop_v4(&self) -> Result<bool> {
        Ok(self.socket.socket.multicast_loop_v4()?)
    }

    /// Sets the value of the `IP_MULTICAST_LOOP` option for this socket.
    ///
    /// If enabled, multicast packets will be looped back to the local socket.
    /// Note that this may not have any effect on IPv6 sockets.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_multicast_loop_v4(false)
    ///     .expect("set_multicast_loop_v4 call failed");
    /// # })
    /// ```
    pub fn set_multicast_loop_v4(&self, multicast_loop_v4: bool) -> Result<()> {
        Ok(self
            .socket
            .socket
            .set_multicast_loop_v4(multicast_loop_v4)?)
    }

    /// Gets the value of the `IPV6_MULTICAST_LOOP` option for this socket.
    ///
    /// For more information about this option, see
    /// [`UdpSocket::set_multicast_loop_v6`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_multicast_loop_v6(false)
    ///     .expect("set_multicast_loop_v6 call failed");
    /// assert_eq!(s.multicast_loop_v6().unwrap(), false);
    /// # })
    /// ```
    pub fn multicast_loop_v6(&self) -> Result<bool> {
        Ok(self.socket.socket.multicast_loop_v6()?)
    }

    /// Sets the value of the `IPV6_MULTICAST_LOOP` option for this socket.
    ///
    /// Controls whether this socket sees the multicast packets it sends itself.
    /// Note that this may not have any affect on IPv4 sockets.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_multicast_loop_v6(false)
    ///     .expect("set_multicast_loop_v6 call failed");
    /// # })
    /// ```
    pub fn set_multicast_loop_v6(&self, multicast_loop_v6: bool) -> Result<()> {
        Ok(self
            .socket
            .socket
            .set_multicast_loop_v6(multicast_loop_v6)?)
    }

    /// Gets the value of the `IP_MULTICAST_TTL` option for this socket.
    ///
    /// For more information about this option, see
    /// [`UdpSocket::set_multicast_ttl_v4`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_multicast_ttl_v4(42)
    ///     .expect("set_multicast_ttl_v4 call failed");
    /// assert_eq!(s.multicast_ttl_v4().unwrap(), 42);
    /// # })
    /// ```
    pub fn multicast_ttl_v4(&self) -> Result<u32> {
        Ok(self.socket.socket.multicast_ttl_v4()?)
    }

    /// Sets the value of the `IP_MULTICAST_TTL` option for this socket.
    ///
    /// Indicates the time-to-live value of outgoing multicast packets for
    /// this socket. The default value is 1 which means that multicast packets
    /// don't leave the local network unless explicitly requested.
    ///
    /// Note that this may not have any effect on IPv6 sockets.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_multicast_ttl_v4(42)
    ///     .expect("set_multicast_ttl_v4 call failed");
    /// # })
    /// ```
    pub fn set_multicast_ttl_v4(&self, multicast_ttl_v4: u32) -> Result<()> {
        Ok(self.socket.socket.set_multicast_ttl_v4(multicast_ttl_v4)?)
    }

    /// Gets the value of the `IP_TTL` option for this socket.
    ///
    /// For more information about this option, see [`UdpSocket::set_ttl`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_ttl(42).expect("set_ttl call failed");
    /// assert_eq!(s.ttl().unwrap(), 42);
    /// # })
    /// ```
    pub fn ttl(&self) -> Result<u32> {
        Ok(self.socket.socket.ttl()?)
    }

    /// Sets the value for the `IP_TTL` option on this socket.
    ///
    /// This value sets the time-to-live field that is used in every packet sent
    /// from this socket.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_ttl(42).expect("set_ttl call failed");
    /// # })
    /// ```
    pub fn set_ttl(&self, ttl: u32) -> Result<()> {
        Ok(self.socket.socket.set_ttl(ttl)?)
    }

    /// Sets the read timeout to the timeout specified.
    ///
    /// If the value specified is [`None`], then read calls will block
    /// indefinitely. An [`Err`] is returned if the zero [`Duration`] is
    /// passed to this method.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # use std::time::Duration;
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    /// # })
    /// ```
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> Result<()> {
        self.socket.set_read_timeout(dur)
    }

    /// Sets the write timeout to the timeout specified.
    ///
    /// If the value specified is [`None`], then write calls will block
    /// indefinitely. An [`Err`] is returned if the zero [`Duration`] is
    /// passed to this method.
    ///
    /// ```no_run
    /// # use glommio::{net::UdpSocket, LocalExecutor};
    /// # use std::time::Duration;
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let s = UdpSocket::bind("127.0.0.1:10000").unwrap();
    /// s.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
    /// # })
    /// ```
    pub fn set_write_timeout(&self, dur: Option<Duration>) -> Result<()> {
        self.socket.set_write_timeout(dur)
    }

    /// Returns the read timeout of this socket.
    pub fn read_timeout(&self) -> Option<Duration> {
        self.socket.read_timeout()
    }

    /// Returns the write timeout of this socket.
    pub fn write_timeout(&self) -> Option<Duration> {
        self.socket.write_timeout()
    }

    /// Receives single datagram on the socket from the remote address to which
    /// it is connected, without removing the message from input queue. On
    /// success, returns the number of bytes peeked.
    ///
    /// The function must be called with valid byte array buf of sufficient size
    /// to hold the message bytes. If a message is too long to fit in the
    /// supplied buffer, excess bytes may be discarded.
    ///
    /// To use this function, [`connect`] must have been called
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{net::UdpSocket, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     receiver
    ///         .connect(sender.local_addr().unwrap())
    ///         .await
    ///         .unwrap();
    ///     sender
    ///         .send_to(&[1; 1], receiver.local_addr().unwrap())
    ///         .await
    ///         .unwrap();
    ///     let mut buf = vec![0; 32];
    ///     let sz = receiver.peek(&mut buf).await.unwrap();
    ///     assert_eq!(sz, 1);
    /// })
    /// ```
    ///
    /// Whether the socket is connected is remembered once it has been seen
    /// to be, so a disconnect made directly on the raw descriptor (a `connect`
    /// to `AF_UNSPEC`) is not noticed: receiving then takes datagrams from
    /// any sender instead of failing.
    ///
    /// [`connect`]: UdpSocket::connect
    pub async fn peek(&self, buf: &mut [u8]) -> Result<usize> {
        self.ensure_connected()?;
        self.socket.peek(buf).await.map_err(Into::into)
    }

    ///Receives a single datagram message on the socket, without removing it
    /// from the queue. On success, returns the number of bytes read and the
    /// origin.
    ///
    /// The function must be called with valid byte array buf of sufficient size
    /// to hold the message bytes. If a message is too long to fit in the
    /// supplied buffer, excess bytes may be discarded.
    pub async fn peek_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr)> {
        let (sz, addr) = self.socket.peek_from(buf).await?;
        let addr = sockaddr_storage_to_std(addr).expect("invalid socket addr for this family!");
        Ok((sz, addr))
    }

    /// Fails with the error `getpeername` gives unless the socket is
    /// connected, asking the kernel only until it first says so.
    fn ensure_connected(&self) -> Result<()> {
        if !self.connected.get() {
            self.peer_addr()?;
            self.connected.set(true);
        }
        Ok(())
    }

    /// Returns the socket address of the remote peer this socket was connected
    /// to.
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        #[cfg(test)]
        crate::sys::test_support::note_peer_lookup();
        self.socket.socket.peer_addr().map_err(Into::into)
    }

    /// Returns the socket address of the local half of this UDP connection.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.socket.socket.local_addr().map_err(Into::into)
    }

    pub(crate) fn from_connected(socket: socket2::Socket) -> UdpSocket {
        Self {
            socket: GlommioDatagram::<net::UdpSocket>::from(socket),
            connected: Cell::new(true),
            connect_gen: Cell::new(0),
        }
    }

    /// Receives a single datagram from the connected peer with `MSG_TRUNC`,
    /// returning `(copied_len, truncated)` where `copied_len <= buf.len()` and
    /// `truncated` is `true` if the datagram exceeded `buf.len()`.
    pub(crate) async fn recv_with_trunc(&self, buf: &mut [u8]) -> Result<(usize, bool)> {
        self.ensure_connected()?;
        self.socket.recv_with_trunc(buf).await.map_err(Into::into)
    }

    /// Receives a single datagram message on the socket from the remote address
    /// to which it is connected.
    ///
    /// On success, returns the number of bytes read.  The function must be
    /// called with valid byte array buf of sufficient size to hold the
    /// message bytes. If a message is too long to fit in the supplied
    /// buffer, excess bytes may be discarded.
    ///
    ///
    /// To use this function, [`connect`] must have been called
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{net::UdpSocket, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     receiver
    ///         .connect(sender.local_addr().unwrap())
    ///         .await
    ///         .unwrap();
    ///     sender
    ///         .send_to(&[1; 1], receiver.local_addr().unwrap())
    ///         .await
    ///         .unwrap();
    ///     let mut buf = vec![0; 32];
    ///     let sz = receiver.recv(&mut buf).await.unwrap();
    ///     assert_eq!(sz, 1);
    /// })
    /// ```
    ///
    /// Whether the socket is connected is remembered once it has been seen
    /// to be, so a disconnect made directly on the raw descriptor (a `connect`
    /// to `AF_UNSPEC`) is not noticed: receiving then takes datagrams from
    /// any sender instead of failing.
    ///
    /// [`connect`]: UdpSocket::connect
    pub async fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        self.ensure_connected()?;
        self.socket.recv(buf).await.map_err(Into::into)
    }

    /// Receives a single datagram message on the socket. On success, returns
    /// the number of bytes read and the origin.
    ///
    /// The function must be called with valid byte array buf of sufficient size
    /// to hold the message bytes. If a message is too long to fit in the
    /// supplied buffer, excess bytes may be discarded.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{net::UdpSocket, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     sender
    ///         .send_to(&[1; 1], receiver.local_addr().unwrap())
    ///         .await
    ///         .unwrap();
    ///     let mut buf = vec![0; 32];
    ///     let (sz, addr) = receiver.recv_from(&mut buf).await.unwrap();
    ///     assert_eq!(sz, 1);
    ///     assert_eq!(addr, sender.local_addr().unwrap());
    /// })
    /// ```
    pub async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr)> {
        let (sz, addr) = self.socket.recv_from(buf).await?;
        let addr = sockaddr_storage_to_std(addr).expect("invalid socket addr for this family!");
        Ok((sz, addr))
    }

    /// Sends data on the socket to the given address. On success, returns the
    /// number of bytes written. Address type can be any implementor of the
    /// [`ToSocketAddrs`] trait. See its documentation for concrete examples.
    ///
    /// Address resolution uses [`ToSocketAddrs`]: IP literals, typed
    /// addresses, address slices, and RFC 6761 `localhost` / `*.localhost`
    /// names resolve synchronously without I/O, while other hostnames are
    /// resolved natively on the executor's `io_uring` reactor (using its
    /// configured [`DnsConfig`](crate::net::DnsConfig)).
    ///
    /// It is possible for `addr` to yield multiple addresses, but `send_to`
    /// will only send data to the first address yielded by `addr`. If `addr`
    /// yields no addresses, an [`io::ErrorKind::InvalidInput`] error is
    /// returned. Because only the first yielded address is used, sending to a
    /// hostname or slice whose first address has an incompatible address
    /// family for this socket (for example, an IPv6 address on an IPv4
    /// socket, or an IPv4 address on a `[::1]`-bound IPv6 socket) returns an
    /// OS error without trying subsequent addresses; use [`connect`] with
    /// [`send`] or resolve explicitly with [`lookup_host`] when dual-stack
    /// address selection is needed.
    ///
    /// Passing a hostname performs a lookup on each call (hitting the
    /// shard-local TTL cache when enabled); pre-resolve to a [`SocketAddr`]
    /// with [`lookup_host`] when sending repeatedly in a hot loop.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{net::UdpSocket, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     sender
    ///         .send_to(&[1; 1], receiver.local_addr().unwrap())
    ///         .await
    ///         .unwrap();
    ///     let mut buf = vec![0; 32];
    ///     let (sz, addr) = receiver.recv_from(&mut buf).await.unwrap();
    ///     assert_eq!(sz, 1);
    ///     assert_eq!(addr, sender.local_addr().unwrap());
    /// })
    /// ```
    ///
    /// [`ToSocketAddrs`]: crate::net::ToSocketAddrs
    /// [`connect`]: UdpSocket::connect
    /// [`send`]: UdpSocket::send
    /// [`lookup_host`]: crate::net::lookup_host
    pub async fn send_to<A: AsyncToSocketAddrs>(&self, buf: &[u8], addr: A) -> Result<usize> {
        let fut = self.prepare_send_to(buf, addr);
        fut.await
    }

    fn prepare_send_to<'a, A: AsyncToSocketAddrs>(
        &'a self,
        buf: &'a [u8],
        addr: A,
    ) -> UdpSendToFuture<'a> {
        let target = dns::resolve_first_addr(&addr).into_connect_target();
        drop(addr);

        match target {
            ConnectTarget::Ready(res) => match res {
                Ok(mut resolved) => match resolved.next() {
                    Some(addr) => {
                        drop(resolved);
                        if self.socket.tx_yolo.get()
                            && self.socket.tx_consecutive.get()
                            && crate::executor().need_preempt()
                        {
                            return UdpSendToFuture::YieldThenSend {
                                socket: self,
                                buf,
                                addr,
                                yielded: false,
                            };
                        }
                        match self.socket.start_send_to(buf, SockaddrStorage::from(addr)) {
                            SendToStart::Ready(Ok(n)) => {
                                self.socket.tx_consecutive.set(true);
                                UdpSendToFuture::ImmediateOk(Some(n))
                            }
                            SendToStart::Ready(Err(err)) => {
                                self.socket.tx_consecutive.set(true);
                                UdpSendToFuture::immediate_err(err.into())
                            }
                            SendToStart::Pending(source) => {
                                self.socket.tx_consecutive.set(false);
                                UdpSendToFuture::Ring {
                                    socket: self,
                                    source,
                                }
                            }
                        }
                    }
                    None => UdpSendToFuture::immediate_err(empty_send_to_addr_error().into()),
                },
                Err(err) => UdpSendToFuture::immediate_err(err.into()),
            },
            ConnectTarget::Hostname { host, port } => {
                UdpSendToFuture::Boxed(Box::pin(self.send_to_hostname(buf, host, port)))
            }
        }
    }

    async fn send_to_hostname(&self, buf: &[u8], host: String, port: u16) -> Result<usize> {
        let mut resolved = dns::resolve_hostname_async(host, port).await?;
        let addr = resolved.next().ok_or_else(empty_send_to_addr_error)?;
        drop(resolved);
        if self.socket.tx_yolo.get()
            && self.socket.tx_consecutive.get()
            && crate::executor().need_preempt()
        {
            self.socket.tx_consecutive.set(false);
            crate::executor().yield_if_needed().await;
        }
        match self.socket.start_send_to(buf, SockaddrStorage::from(addr)) {
            SendToStart::Ready(res) => {
                self.socket.tx_consecutive.set(true);
                res.map_err(Into::into)
            }
            SendToStart::Pending(source) => {
                self.socket.tx_consecutive.set(false);
                let ret = source.collect_rw().await?;
                self.socket.tx_yolo.set(true);
                Ok(ret)
            }
        }
    }

    /// Sends data on the socket to the remote address to which it is connected.
    ///
    /// [`UdpSocket::connect`] will connect this socket to a remote address.
    /// This method will fail if the socket is not connected.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{net::UdpSocket, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    ///     sender
    ///         .connect(receiver.local_addr().unwrap())
    ///         .await
    ///         .unwrap();
    ///     sender.send(&[1; 1]).await.unwrap();
    /// })
    /// ```
    ///
    /// `[UdpSocket::connect`]: UdpSocket::connect
    pub async fn send(&self, buf: &[u8]) -> Result<usize> {
        self.socket.send(buf).await.map_err(Into::into)
    }

    #[cfg(test)]
    pub(crate) fn rx_yolo(&self) -> bool {
        self.socket.rx_yolo.get()
    }

    #[cfg(test)]
    pub(crate) fn tx_yolo(&self) -> bool {
        self.socket.tx_yolo.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        net::{DnsConfig, DnsError, TcpKeepalive, TcpListener, TcpListenerBuilder},
        timer::Timer,
        LocalExecutorBuilder,
    };
    use futures_lite::future::{poll_once, yield_now};
    use hickory_proto::{
        op::{Message, OpCode, ResponseCode},
        rr::{
            rdata::{A, AAAA, SOA},
            Name, RData, Record, RecordType,
        },
    };
    use nix::sys::socket::{MsgFlags, SockaddrIn};
    use rusty_fork::rusty_fork_test;
    use socket2::SockRef;
    use std::{
        net::IpAddr,
        os::fd::OwnedFd,
        rc::Rc,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    };

    macro_rules! connected_pair {
        () => {{
            let s1 = UdpSocket::bind("127.0.0.1:0").unwrap();
            let s2 = UdpSocket::bind("127.0.0.1:0").unwrap();
            s1.connect(s2.local_addr().unwrap()).await.unwrap();
            s2.connect(s1.local_addr().unwrap()).await.unwrap();
            (s1, s2)
        }};
    }

    /// The holder takes a port, and the second socket is then confined to
    /// that one port (`IP_LOCAL_PORT_RANGE`, Linux 6.3), so the kernel's
    /// choice for port 0 is either the held port or nothing. Skips on a
    /// kernel without the option.
    #[test]
    fn binding_port_zero_never_shares_a_port_another_socket_holds() {
        test_executor!(async move {
            const IP_LOCAL_PORT_RANGE: libc::c_int = 51;
            let holder = UdpSocket::bind("127.0.0.1:0").unwrap();
            let port = u32::from(holder.local_addr().unwrap().port());
            let range = port | (port << 16);
            let sk = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
            let set = unsafe {
                libc::setsockopt(
                    sk.as_raw_fd(),
                    libc::IPPROTO_IP,
                    IP_LOCAL_PORT_RANGE,
                    &range as *const u32 as *const libc::c_void,
                    std::mem::size_of::<u32>() as libc::socklen_t,
                )
            };
            if set != 0 {
                assert_eq!(
                    io::Error::last_os_error().raw_os_error(),
                    Some(libc::ENOPROTOOPT)
                );
                return;
            }
            let any = socket2::SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
            let err = bind_shared(&sk, &any).expect_err("bound a port another socket holds");
            assert_eq!(err.raw_os_error(), Some(libc::EADDRINUSE));
        });
    }

    /// A bind to port 0 still sets `SO_REUSEPORT`, only after the bind, so
    /// other executors can join the port it chose.
    #[test]
    fn executors_can_still_bind_the_port_a_port_zero_bind_chose() {
        test_executor!(async move {
            let first = UdpSocket::bind("127.0.0.1:0").unwrap();
            let second = UdpSocket::bind(first.local_addr().unwrap()).unwrap();
            assert_eq!(first.local_addr().unwrap(), second.local_addr().unwrap());
        });
    }

    #[test]
    fn send_to_through_the_ring_sends_the_whole_datagram() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            sender.socket.tx_yolo.set(false);
            let sent = sender
                .send_to(&[7u8; 100], receiver.local_addr().unwrap())
                .await
                .unwrap();
            assert_eq!(sent, 100);
            let mut buf = [0u8; 256];
            let (n, _) = receiver.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], &[7u8; 100]);
        });
    }

    #[should_panic]
    #[test]
    fn udp_unconnected_recv() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut buf = [0u8; 1];
            receiver.recv(&mut buf).await.unwrap();
        });
    }

    #[should_panic]
    #[test]
    fn udp_unconnected_peek() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut buf = [0u8; 1];
            receiver.peek(&mut buf).await.unwrap();
        });
    }

    #[should_panic]
    #[test]
    fn udp_unconnected_send() {
        test_executor!(async move {
            let conn = UdpSocket::bind("127.0.0.1:0").unwrap();
            conn.send(&[1]).await.unwrap();
        });
    }

    #[test]
    /// We can't rely on how the load balancing will happen, so we just send a
    /// bunch. There seems to be affinity, so every time we send we create a
    /// new source address.
    ///
    /// The sending waits until both executors have bound. An executor that
    /// binds after the last datagram has gone waits forever for its own, and
    /// a loaded machine can take longer than any fixed pause to start one.
    fn multi_executor_bind_works() {
        test_executor!(async move {
            let addr_picker = UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = addr_picker.local_addr().unwrap();
            let bound = Arc::new(AtomicUsize::new(0));

            let ex1_bound = bound.clone();
            let ex1 = LocalExecutorBuilder::default()
                .spawn(move || async move {
                    let socket = UdpSocket::bind(addr).unwrap();
                    ex1_bound.fetch_add(1, Ordering::Release);
                    let mut buf = [0u8; 1];
                    println!("will receive");
                    let (sz, _) = socket.recv_from(&mut buf).await.unwrap();
                    assert_eq!(sz, 1);
                    assert_eq!(buf[0], 65);
                    println!("received1");
                })
                .unwrap();

            let ex2_bound = bound.clone();
            let ex2 = LocalExecutorBuilder::default()
                .spawn(move || async move {
                    let socket = UdpSocket::bind(addr).unwrap();
                    ex2_bound.fetch_add(1, Ordering::Release);
                    let mut buf = [0u8; 1];
                    let (sz, _) = socket.recv_from(&mut buf).await.unwrap();
                    assert_eq!(sz, 1);
                    assert_eq!(buf[0], 65);
                })
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(30);
            while bound.load(Ordering::Acquire) < 2 {
                assert!(Instant::now() < deadline, "an executor never bound");
                Timer::new(Duration::from_millis(1)).await;
            }

            for _ in 0..1000 {
                let client = UdpSocket::bind("127.0.0.1:0").unwrap();
                client.send_to(&[65; 1], addr).await.unwrap();
            }

            ex1.join().unwrap();
            ex2.join().unwrap();
        });
    }

    #[test]
    fn udp_connect_peers() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver
                .connect(sender.local_addr().unwrap())
                .await
                .unwrap();
            sender
                .connect(receiver.local_addr().unwrap())
                .await
                .unwrap();

            assert_eq!(receiver.peer_addr().unwrap(), sender.local_addr().unwrap());
            assert_eq!(sender.peer_addr().unwrap(), receiver.local_addr().unwrap());
        });
    }

    #[test]
    fn udp_connected_ping_pong() {
        test_executor!(async move {
            let (receiver, sender) = connected_pair!();
            sender.send(&[65u8; 1]).await.unwrap();

            let mut buf = [0u8; 1];
            assert_eq!(1, receiver.recv(&mut buf).await.unwrap());
            assert_eq!(buf[0], 65);

            receiver.send(&[64u8; 1]).await.unwrap();
            let mut buf = [0u8; 1];
            assert_eq!(1, sender.recv(&mut buf).await.unwrap());
            assert_eq!(buf[0], 64);
        });
    }

    /// Because we are connected, those messages will never arrive.
    #[test]
    fn udp_connected_recv_filter() {
        test_executor!(async move {
            let (receiver, sender) = connected_pair!();
            let other_sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            for _ in 0..10 {
                sender.send(&[65u8; 1]).await.unwrap();
                other_sender
                    .send_to(&[64u8; 1], receiver.local_addr().unwrap())
                    .await
                    .unwrap();
            }

            for _ in 0..10 {
                let mut buf = [0u8; 1];
                assert_eq!(1, receiver.recv(&mut buf).await.unwrap());
                assert_eq!(buf[0], 65);
            }
        });
    }

    #[test]
    fn zero_sized_send() {
        test_executor!(async move {
            let (receiver, sender) = connected_pair!();

            let recv_handle = crate::spawn_local(async move {
                let mut buf = [0u8; 10];
                let sz = receiver.recv(&mut buf).await.unwrap();
                assert_eq!(sz, 0);
            })
            .detach();

            Timer::new(Duration::from_millis(100)).await;

            sender.send(&[]).await.unwrap();
            recv_handle.await.unwrap();
        });
    }

    #[test]
    fn peek() {
        test_executor!(async move {
            let (receiver, sender) = connected_pair!();

            let receiver_handle = crate::spawn_local(async move {
                for _ in 0..10 {
                    let mut buf = [0u8; 40];
                    let sz = receiver.peek(&mut buf).await.unwrap();
                    assert_eq!(sz, 4);
                    assert_eq!(&buf[0..4], b"msg1");
                }

                let mut buf = [0u8; 40];
                let sz = receiver.recv(&mut buf).await.unwrap();
                assert_eq!(sz, 4);
                assert_eq!(&buf[0..4], b"msg1");
            })
            .detach();

            sender.send(b"msg1").await.unwrap();

            receiver_handle.await.unwrap();
        });
    }

    #[test]
    fn a_connected_udp_peek_times_out_on_a_silent_peer() {
        test_executor!(async move {
            let (receiver, _silent) = connected_pair!();
            receiver
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let peek = crate::timer::timeout(Duration::from_secs(2), async {
                Ok(receiver.peek(&mut [0u8; 8]).await)
            })
            .await
            .expect("the peek timeout never fired");
            assert_eq!(
                io::Error::from(peek.unwrap_err()).kind(),
                io::ErrorKind::TimedOut
            );
        });
    }

    /// Peeks a queued datagram twice, through the direct syscall and then
    /// through the ring, and `recv` still finds it afterwards.
    #[test]
    fn a_udp_peek_leaves_a_queued_datagram_for_recv() {
        test_executor!(async move {
            let (receiver, sender) = connected_pair!();
            receiver
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            sender.send(b"msg1").await.unwrap();
            for yolo in [true, false] {
                receiver.socket.rx_yolo.set(yolo);
                let mut buf = [0u8; 8];
                assert_eq!(receiver.peek(&mut buf).await.unwrap(), 4);
                assert_eq!(&buf[..4], b"msg1");
            }
            let mut buf = [0u8; 8];
            assert_eq!(receiver.recv(&mut buf).await.unwrap(), 4);
            assert_eq!(&buf[..4], b"msg1");
        });
    }

    /// Sends first and then receive, so will hit the nonblocking path.
    #[test]
    fn peekfrom_non_blocking() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = receiver.local_addr().unwrap();

            sender.send_to(&[1], addr).await.unwrap();

            let mut buf = [0u8; 1];
            let (sz, from) = receiver.peek_from(&mut buf).await.unwrap();
            assert_eq!(sz, 1);
            assert_eq!(from, sender.local_addr().unwrap());
        });
    }

    /// Like the previous test, but recvs first so likely hits the io_uring
    /// path.
    #[test]
    fn peekfrom_blocking() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();

            let addr = receiver.local_addr().unwrap();

            let receive_handle = crate::spawn_local(async move {
                let mut buf = [0u8; 1];
                for _ in 0..10 {
                    let (sz, _) = receiver
                        .socket
                        .recv_from_blocking::<SockaddrIn>(&mut buf, MsgFlags::MSG_PEEK)
                        .await
                        .unwrap();
                    assert_eq!(sz, 1);
                }
                let (_, from) = receiver
                    .socket
                    .recv_from_blocking(&mut buf, MsgFlags::MSG_PEEK)
                    .await
                    .unwrap();
                sockaddr_storage_to_std(from).expect("invalid socket addr for this family!")
            })
            .detach();

            Timer::new(Duration::from_millis(100)).await;
            let sender_addr = sender.local_addr().unwrap();
            sender.send_to(&[1], addr).await.unwrap();

            let from = receive_handle.await.unwrap();
            assert_eq!(from, sender_addr);
        });
    }

    /// Sends first and then receive, so will hit the nonblocking path.
    #[test]
    fn recvfrom_non_blocking() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = receiver.local_addr().unwrap();

            sender.send_to(&[1], addr).await.unwrap();

            let mut buf = [0u8; 1];
            let (sz, from) = receiver.recv_from(&mut buf).await.unwrap();
            assert_eq!(sz, 1);
            assert_eq!(from, sender.local_addr().unwrap());
        });
    }

    /// Like the previous test, but recvs first so likely hits the io_uring
    /// path.
    #[test]
    fn recvfrom_blocking() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();

            let addr = receiver.local_addr().unwrap();

            let receive_handle = crate::spawn_local(async move {
                let mut buf = [0u8; 1];
                let (sz, from) = receiver
                    .socket
                    .recv_from_blocking(&mut buf, MsgFlags::empty())
                    .await
                    .unwrap();
                assert_eq!(sz, 1);
                sockaddr_storage_to_std(from).expect("invalid socket addr for this family!")
            })
            .detach();

            Timer::new(Duration::from_millis(100)).await;
            let sender_addr = sender.local_addr().unwrap();
            sender.send_to(&[1], addr).await.unwrap();

            let from = receive_handle.await.unwrap();
            assert_eq!(from, sender_addr);
        });
    }

    #[test]
    fn sendto() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let me = UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver.connect(me.local_addr().unwrap()).await.unwrap();

            let addr = receiver.local_addr().unwrap();
            me.send_to(&[65u8; 1], addr).await.unwrap();

            let mut buf = [0u8; 1];
            let sz = receiver.recv(&mut buf).await.unwrap();
            assert_eq!(sz, 1);
            assert_eq!(buf[0], 65u8);
        });
    }

    #[test]
    fn sendto_blocking() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = receiver.local_addr().unwrap();

            let sockaddr = SockaddrStorage::from(addr);
            let me = UdpSocket::bind("127.0.0.1:0").unwrap();
            me.socket
                .send_to_blocking(&[65u8; 1], sockaddr)
                .await
                .unwrap();

            receiver.connect(me.local_addr().unwrap()).await.unwrap();
            let mut buf = [0u8; 1];
            let sz = receiver.recv(&mut buf).await.unwrap();
            assert_eq!(sz, 1);
            assert_eq!(buf[0], 65u8);
        });
    }

    /// The receiving buffer is zeroed memory of which only the first page
    /// is ever written.
    #[test]
    fn a_peek_into_a_buffer_of_four_gib_sees_the_datagram() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver
                .connect(sender.local_addr().unwrap())
                .await
                .unwrap();
            sender
                .send_to(b"hello", receiver.local_addr().unwrap())
                .await
                .unwrap();
            let mut buf = vec![0; 1 << 32];
            assert_eq!(receiver.peek(&mut buf).await.unwrap(), 5);
            assert_eq!(&buf[..5], b"hello");
        });
    }

    /// Guards against every `recv` and `peek` on a socket connected through
    /// `connect` asking the kernel for its peer again.
    #[test]
    fn recv_and_peek_on_a_connected_socket_do_not_look_up_the_peer() {
        test_executor!(async move {
            let (receiver, sender) = connected_pair!();
            let before = crate::sys::test_support::peer_lookups();
            for _ in 0..4 {
                sender.send(b"ping").await.unwrap();
                let mut buf = [0u8; 8];
                assert_eq!(receiver.peek(&mut buf).await.unwrap(), 4);
                assert_eq!(receiver.recv(&mut buf).await.unwrap(), 4);
            }
            assert_eq!(crate::sys::test_support::peer_lookups() - before, 0);
        });
    }

    /// A socket connected before glommio saw it is found connected by its
    /// first receive, and not asked again.
    #[test]
    fn a_socket_connected_outside_glommio_looks_up_its_peer_once() {
        test_executor!(async move {
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            let std_receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            std_receiver.connect(sender.local_addr().unwrap()).unwrap();
            let receiver = UdpSocket::from(Socket::from(std_receiver));
            let before = crate::sys::test_support::peer_lookups();
            for _ in 0..4 {
                sender
                    .send_to(b"ping", receiver.local_addr().unwrap())
                    .await
                    .unwrap();
                let mut buf = [0u8; 8];
                assert_eq!(receiver.peek(&mut buf).await.unwrap(), 4);
                assert_eq!(receiver.recv(&mut buf).await.unwrap(), 4);
            }
            assert_eq!(crate::sys::test_support::peer_lookups() - before, 1);
        });
    }

    /// A `connect` to port 0 succeeds but leaves no peer, so `recv` keeps
    /// failing with `ENOTCONN` as `getpeername` does.
    #[test]
    fn a_socket_connected_to_port_zero_still_refuses_recv() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver.connect("127.0.0.1:0").await.unwrap();
            receiver
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut buf = [0u8; 8];
            let err = receiver.recv(&mut buf).await.unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ENOTCONN));
            let err = receiver.peek(&mut buf).await.unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ENOTCONN));
        });
    }

    /// An unconnected socket refuses `recv` and `peek` with `ENOTCONN` every
    /// time, and a refusal is not remembered: once the socket is connected,
    /// here behind glommio's back, `recv` works.
    #[test]
    fn an_unconnected_socket_keeps_refusing_until_it_is_connected() {
        test_executor!(async move {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let not_connected = |res: Result<usize>| {
                matches!(
                    res,
                    Err(crate::GlommioError::IoError(ref e))
                        if e.raw_os_error() == Some(libc::ENOTCONN)
                )
            };
            let mut buf = [0u8; 8];
            for _ in 0..2 {
                assert!(not_connected(receiver.recv(&mut buf).await));
                assert!(not_connected(receiver.peek(&mut buf).await));
            }
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            let SocketAddr::V4(peer) = sender.local_addr().unwrap() else {
                unreachable!("bound to an IPv4 address")
            };
            nix::sys::socket::connect(receiver.as_raw_fd(), &SockaddrIn::from(peer)).unwrap();
            sender
                .send_to(b"ping", receiver.local_addr().unwrap())
                .await
                .unwrap();
            assert_eq!(receiver.recv(&mut buf).await.unwrap(), 4);
        });
    }

    #[test]
    fn broadcast() {
        test_executor!(async move {
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            s.set_broadcast(false).expect("set_broadcast call failed");
            assert!(!s.broadcast().unwrap());
        });
    }

    #[test]
    fn multicast_v4() {
        test_executor!(async move {
            let multicast_addr = Ipv4Addr::new(239, 0, 0, 0);
            assert!(multicast_addr.is_multicast());
            let interface_addr = Ipv4Addr::new(0, 0, 0, 0);
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            s.join_multicast_v4(&multicast_addr, &interface_addr)
                .unwrap();
            s.leave_multicast_v4(&multicast_addr, &interface_addr)
                .unwrap();
        });
    }

    #[test]
    fn multicast_v6() {
        test_executor!(async move {
            let multicast_addr = Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0);
            assert!(multicast_addr.is_multicast());
            let s = UdpSocket::bind("::1:0").unwrap();
            s.join_multicast_v6(&multicast_addr, 0).unwrap();
            s.leave_multicast_v6(&multicast_addr, 0).unwrap();
        });
    }

    #[test]
    fn set_multicast_loop_v4() {
        test_executor!(async move {
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            s.set_multicast_loop_v4(false)
                .expect("set_multicast_loop_v4 call failed");
            assert!(!s.multicast_loop_v4().unwrap());
        });
    }

    #[test]
    fn set_multicast_loop_v6() {
        test_executor!(async move {
            let s = UdpSocket::bind("::1:0").unwrap();
            s.set_multicast_loop_v6(false)
                .expect("set_multicast_loop_v6 call failed");
            assert!(!s.multicast_loop_v6().unwrap());
        });
    }

    #[test]
    fn set_multicast_ttl_v4() {
        test_executor!(async move {
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            s.set_multicast_ttl_v4(42)
                .expect("set_multicast_ttl_v4 call failed");
            assert_eq!(s.multicast_ttl_v4().unwrap(), 42);
        });
    }

    #[test]
    fn set_ttl() {
        test_executor!(async move {
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            s.set_ttl(42).expect("set_ttl call failed");
            assert_eq!(s.ttl().unwrap(), 42);
        });
    }

    /// Regression test for #124: `UdpSocket` `peek`, `recv`, `peek_from`,
    /// `recv_from`, and `recv_with_trunc` with an empty buffer must not panic
    /// inside the reactor on either the `yolo` path or the `io_uring` path,
    /// must wait for a datagram (honoring `read_timeout`), and must report
    /// truncation accurately for empty vs. non-empty datagrams.
    #[test]
    fn udp_empty_buffer_peek_recv_and_trunc_both_yolo_and_ring() {
        test_executor!(async move {
            let (s1, s2) = connected_pair!();
            let mut buf = [0u8; 32];

            s2.send(b"yolo_peek").await.unwrap();
            assert_eq!(s1.peek(&mut []).await.unwrap(), 0);
            let n = s1.recv(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"yolo_peek");

            s2.send(b"yolo_drop").await.unwrap();
            assert_eq!(s1.recv(&mut []).await.unwrap(), 0);
            s2.send(b"yolo_trunc").await.unwrap();
            assert_eq!(s1.recv_with_trunc(&mut []).await.unwrap(), (0, true));
            s2.send(&[]).await.unwrap();
            assert_eq!(s1.recv_with_trunc(&mut []).await.unwrap(), (0, false));

            let sender = crate::spawn_local(async move {
                Timer::new(Duration::from_millis(15)).await;
                s2.send(b"ring_peek").await.unwrap();
                Timer::new(Duration::from_millis(15)).await;
                s2.send(b"ring_drop").await.unwrap();
                s2.send(b"ring_keep").await.unwrap();
                Timer::new(Duration::from_millis(15)).await;
                s2.send(b"ring_trunc").await.unwrap();
                Timer::new(Duration::from_millis(15)).await;
                s2.send(&[]).await.unwrap();
                s2
            });

            assert_eq!(s1.peek(&mut []).await.unwrap(), 0);
            let n = s1.recv(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"ring_peek");

            assert_eq!(s1.recv(&mut []).await.unwrap(), 0);
            let n = s1.recv(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"ring_keep");

            assert_eq!(s1.recv_with_trunc(&mut []).await.unwrap(), (0, true));
            assert_eq!(s1.recv_with_trunc(&mut []).await.unwrap(), (0, false));
            let _s2 = sender.await;

            s1.set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let err: io::Error = s1.peek(&mut []).await.unwrap_err().into();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            let err: io::Error = s1.recv(&mut []).await.unwrap_err().into();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);

            let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let rx_addr = rx.local_addr().unwrap();
            let tx_addr = tx.local_addr().unwrap();

            tx.send_to(b"hello", rx_addr).await.unwrap();
            assert_eq!(rx.peek_from(&mut []).await.unwrap(), (0, tx_addr));
            let (n, addr) = rx.recv_from(&mut buf).await.unwrap();
            assert_eq!((&buf[..n], addr), (&b"hello"[..], tx_addr));

            let sender = crate::spawn_local(async move {
                Timer::new(Duration::from_millis(15)).await;
                tx.send_to(b"from_peek", rx_addr).await.unwrap();
                Timer::new(Duration::from_millis(15)).await;
                tx.send_to(b"from_drop", rx_addr).await.unwrap();
                tx.send_to(b"from_keep", rx_addr).await.unwrap();
                tx
            });

            assert_eq!(rx.peek_from(&mut []).await.unwrap(), (0, tx_addr));
            let (n, addr) = rx.recv_from(&mut buf).await.unwrap();
            assert_eq!((&buf[..n], addr), (&b"from_peek"[..], tx_addr));

            assert_eq!(rx.recv_from(&mut []).await.unwrap(), (0, tx_addr));
            let (n, addr) = rx.recv_from(&mut buf).await.unwrap();
            assert_eq!((&buf[..n], addr), (&b"from_keep"[..], tx_addr));
            let _tx = sender.await;

            rx.set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let err: io::Error = rx.peek_from(&mut []).await.unwrap_err().into();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            let err: io::Error = rx.recv_from(&mut []).await.unwrap_err().into();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        });
    }

    /// Verifies `recv_with_trunc` reports truncation cleanly without panicking
    /// on both the immediate `yolo` path and the asynchronous `io_uring` path,
    /// and that a connected UDP socket immediately surfaces `ECONNREFUSED`
    /// upon ICMP port-unreachable on loopback.
    #[test]
    fn recv_with_trunc_and_connected_econnrefused() {
        test_executor!(async move {
            let (s1, s2) = connected_pair!();
            let big = vec![0xABu8; 64];
            let small = vec![0xCDu8; 16];

            s2.send(&big).await.unwrap();
            let mut buf = [0u8; 32];
            let (copied, truncated) = s1.recv_with_trunc(&mut buf).await.unwrap();
            assert_eq!(copied, 32);
            assert!(truncated);
            assert!(buf.iter().all(|&b| b == 0xAB));

            s2.send(&small).await.unwrap();
            let (copied, truncated) = s1.recv_with_trunc(&mut buf).await.unwrap();
            assert_eq!(copied, 16);
            assert!(!truncated);
            assert!(buf[..16].iter().all(|&b| b == 0xCD));

            let sender = crate::spawn_local(async move {
                Timer::new(Duration::from_millis(10)).await;
                s2.send(&big).await.unwrap();
                Timer::new(Duration::from_millis(10)).await;
                s2.send(&small).await.unwrap();
            });
            let (copied, truncated) = s1.recv_with_trunc(&mut buf).await.unwrap();
            assert_eq!(copied, 32);
            assert!(truncated);
            assert!(buf.iter().all(|&b| b == 0xAB));

            let (copied, truncated) = s1.recv_with_trunc(&mut buf).await.unwrap();
            assert_eq!(copied, 16);
            assert!(!truncated);
            assert!(buf[..16].iter().all(|&b| b == 0xCD));
            sender.await;

            let ephemeral = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let closed_addr = ephemeral.local_addr().unwrap();
            drop(ephemeral);

            let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
            sock.bind(&socket2::SockAddr::from(SocketAddr::from((
                Ipv4Addr::UNSPECIFIED,
                0,
            ))))
            .unwrap();
            sock.connect(&socket2::SockAddr::from(closed_addr)).unwrap();
            let client = UdpSocket::from_connected(sock);

            let start = Instant::now();
            client.send(b"ping").await.unwrap();
            let err = client.recv_with_trunc(&mut buf).await.unwrap_err();
            let io_err: io::Error = err.into();
            assert_eq!(io_err.kind(), io::ErrorKind::ConnectionRefused);
            assert!(
                start.elapsed() < Duration::from_millis(50),
                "connected UDP ECONNREFUSED took {:?}",
                start.elapsed()
            );
        });
    }

    fn assert_io_err_kind<T>(res: Result<T>, expected: io::ErrorKind) -> io::Error {
        match res {
            Ok(_) => panic!("expected Err({expected:?}), got Ok"),
            Err(GlommioError::IoError(err)) => {
                assert_eq!(
                    err.kind(),
                    expected,
                    "expected ErrorKind::{expected:?}, got {err:?}"
                );
                err
            }
            Err(other) => panic!("expected GlommioError::IoError({expected:?}), got {other:?}"),
        }
    }

    fn assert_raw_os_err<T>(res: Result<T>, expected: libc::c_int) -> io::Error {
        match res {
            Ok(_) => panic!("expected OS error {expected}, got Ok"),
            Err(GlommioError::IoError(err)) => {
                assert_eq!(
                    err.raw_os_error(),
                    Some(expected),
                    "expected raw OS error {expected}, got {err:?}"
                );
                err
            }
            Err(other) => panic!("expected GlommioError::IoError({expected}), got {other:?}"),
        }
    }

    fn is_ipv6_unavailable(err: &GlommioError<()>) -> bool {
        matches!(
            err.raw_os_error(),
            Some(libc::EADDRNOTAVAIL | libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT)
        )
    }

    fn make_test_soa(zone: &str) -> Record {
        Record::from_rdata(
            Name::from_ascii(zone).unwrap(),
            60,
            RData::SOA(SOA::new(
                Name::from_ascii("ns.test.").unwrap(),
                Name::from_ascii("admin.test.").unwrap(),
                1,
                3600,
                600,
                86400,
                60,
            )),
        )
    }

    #[cfg(not(miri))]
    fn count_open_fds() -> usize {
        std::fs::read_dir("/proc/self/fd")
            .expect("failed to read /proc/self/fd")
            .count()
    }

    /// Lowers the process's soft `RLIMIT_NOFILE` so that exactly `spare`
    /// lowest-numbered file descriptor slots remain available above the
    /// currently open descriptors.
    ///
    /// SAFETY:
    /// - `libc::getrlimit` and `libc::setrlimit`: passed valid, properly
    ///   aligned stack-allocated `libc::rlimit` pointers with
    ///   `new_cur <= limit.rlim_max`, invoked only inside a single-threaded
    ///   `rusty_fork_test!` child process so lowering the process-wide soft
    ///   limit cannot interfere with sibling tests.
    /// - `libc::dup(0)`: duplicates inherited stdin (`fd 0`) without aliasing
    ///   or closing any existing descriptor; the returned descriptor is
    ///   asserted non-negative before use.
    /// - `libc::close(probe)`: closes only the freshly `dup`'d descriptor
    ///   created on the line immediately above, which has no other owner.
    /// - `OwnedFd::from_raw_fd(fd)`: takes unique ownership of each freshly
    ///   `dup`'d descriptor (`fd >= 0`) so all probe descriptors are closed
    ///   when `probes` is dropped.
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

    /// Regression: verifies that `UdpSocket::send_to` and `UdpSocket::connect`
    /// resolve hostnames asynchronously on the executor's `io_uring` reactor
    /// against a loopback mock UDP DNS server (gating each reply until the
    /// sibling 5 ms `Timer` ticker advances by at least 5 ticks) without
    /// blocking the executor thread, and that subsequent calls hit the
    /// shard-local DNS TTL cache with zero extra network queries.
    #[test]
    fn udp_async_dns_non_blocking_and_shard_cache_hit() {
        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        LocalExecutorBuilder::default()
            .dns_config(
                DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(5))
                    .attempts(1)
                    .use_hosts_file(false)
                    .cache_capacity(64),
            )
            .make()
            .unwrap()
            .run(async move {
                let ticks = Rc::new(Cell::new(0usize));
                let stop = Rc::new(Cell::new(false));
                let ticker = crate::spawn_local({
                    let ticks = Rc::clone(&ticks);
                    let stop = Rc::clone(&stop);
                    async move {
                        while !stop.get() {
                            Timer::new(Duration::from_millis(5)).await;
                            ticks.set(ticks.get() + 1);
                        }
                    }
                });

                let dns_sock = Rc::new(UdpSocket::from(Socket::from(mock_udp)));
                let dns_queries = Rc::new(Cell::new(0usize));
                let dns_task = crate::spawn_local({
                    let dns_sock = Rc::clone(&dns_sock);
                    let dns_queries = Rc::clone(&dns_queries);
                    let ticks = Rc::clone(&ticks);
                    let stop = Rc::clone(&stop);
                    async move {
                        let mut buf = [0u8; 2048];
                        loop {
                            let Ok((n, peer)) = dns_sock.recv_from(&mut buf).await else {
                                break;
                            };
                            let Ok(req) = Message::from_vec(&buf[..n]) else {
                                continue;
                            };
                            dns_queries.set(dns_queries.get() + 1);
                            let reply_sock = Rc::clone(&dns_sock);
                            let ticks = Rc::clone(&ticks);
                            let stop = Rc::clone(&stop);
                            crate::spawn_local(async move {
                                let goal = ticks.get() + 5;
                                while !stop.get() && ticks.get() < goal {
                                    Timer::new(Duration::from_millis(2)).await;
                                }
                                let q = req.queries[0].clone();
                                let qname = q.name.to_ascii().to_ascii_lowercase();
                                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                                resp.add_query(q.clone());
                                match (qname.as_str(), q.query_type) {
                                    ("delayed.test.", RecordType::A)
                                    | ("delayed-connect.test.", RecordType::A) => {
                                        resp.add_answer(Record::from_rdata(
                                            q.name,
                                            60,
                                            RData::A(A(Ipv4Addr::LOCALHOST)),
                                        ));
                                    }
                                    ("delayed.test.", RecordType::AAAA)
                                    | ("delayed-connect.test.", RecordType::AAAA) => {
                                        resp.add_authority(make_test_soa("test."));
                                    }
                                    _ => {
                                        resp.metadata.response_code = ResponseCode::NXDomain;
                                    }
                                }
                                let _ = reply_sock.send_to(&resp.to_vec().unwrap(), peer).await;
                            })
                            .detach();
                        }
                    }
                });

                let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
                let recv_addr = receiver.local_addr().unwrap();
                let sender = UdpSocket::bind("127.0.0.1:0").unwrap();

                ticks.set(0);
                let sent = sender
                    .send_to(b"hello-dns", ("delayed.test", recv_addr.port()))
                    .await
                    .unwrap();
                assert_eq!(sent, 9);
                let send_to_ticks = ticks.get();
                assert!(
                    send_to_ticks >= 5,
                    "UdpSocket::send_to blocked sibling timer: ticks={send_to_ticks}"
                );
                assert_eq!(
                    dns_queries.get(),
                    2,
                    "expected 1 A + 1 AAAA query for delayed.test"
                );

                let mut buf = [0u8; 32];
                let (n, from) = receiver.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"hello-dns");
                assert_eq!(from, sender.local_addr().unwrap());

                let sent_cached = sender
                    .send_to(b"cached-dns", ("delayed.test", recv_addr.port()))
                    .await
                    .unwrap();
                assert_eq!(sent_cached, 10);
                assert_eq!(
                    dns_queries.get(),
                    2,
                    "second send_to must hit shard TTL cache without extra network queries"
                );
                let (n, _) = receiver.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"cached-dns");

                ticks.set(0);
                let connector = UdpSocket::bind("127.0.0.1:0").unwrap();
                connector
                    .connect(("delayed-connect.test", recv_addr.port()))
                    .await
                    .unwrap();
                let connect_ticks = ticks.get();
                assert!(
                    connect_ticks >= 5,
                    "UdpSocket::connect blocked sibling timer: ticks={connect_ticks}"
                );
                assert_eq!(connector.peer_addr().unwrap(), recv_addr);
                assert_eq!(
                    dns_queries.get(),
                    4,
                    "expected 2 additional queries for delayed-connect.test"
                );
                connector.send(b"connected-dns").await.unwrap();
                let (n, from) = receiver.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"connected-dns");
                assert_eq!(from, connector.local_addr().unwrap());

                let connector2 = UdpSocket::bind("127.0.0.1:0").unwrap();
                connector2
                    .connect(("delayed-connect.test", recv_addr.port()))
                    .await
                    .unwrap();
                assert_eq!(connector2.peer_addr().unwrap(), recv_addr);
                assert_eq!(
                    dns_queries.get(),
                    4,
                    "second connect must hit shard TTL cache without extra network queries"
                );

                stop.set(true);
                ticker.await;
                dns_task.cancel().await;
            });
    }

    /// Regression + Design Guard: verifies `UdpSocket::send_to` sends strictly
    /// to the first yielded address across both `tx_yolo = true` and
    /// `tx_yolo = false`, surfacing `EAFNOSUPPORT` on IPv4 + `[::1, 127.0.0.1]`
    /// with 0 packets sent, `ENETUNREACH` on `[::1]`-bound IPv6 + `"localhost"`,
    /// succeeding on dual-stack `[::]` (`IPV6_V6ONLY = 0`) + `"localhost"`,
    /// and returning `ErrorKind::InvalidInput` on empty address slices.
    #[test]
    fn udp_send_to_dual_stack_and_family_mismatch_matrix() {
        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        LocalExecutorBuilder::default()
            .dns_config(
                DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(2))
                    .attempts(1)
                    .use_hosts_file(false)
                    .cache_capacity(0),
            )
            .make()
            .unwrap()
            .run(async move {
                let dns_sock = UdpSocket::from(Socket::from(mock_udp));
                let dns_task = crate::spawn_local(async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = dns_sock.recv_from(&mut buf).await else {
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
                            ("dual.test.", RecordType::AAAA) => {
                                resp.add_answer(Record::from_rdata(
                                    q.name,
                                    60,
                                    RData::AAAA(AAAA(Ipv6Addr::LOCALHOST)),
                                ));
                            }
                            ("dual.test.", RecordType::A) => {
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
                        let _ = dns_sock.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                });

                let v4_recv = UdpSocket::bind("127.0.0.1:0").unwrap();
                let v4_recv_addr = v4_recv.local_addr().unwrap();
                let v6_same_port = SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::LOCALHOST,
                    v4_recv_addr.port(),
                    0,
                    0,
                ));

                for yolo in [true, false] {
                    let v4_sender = UdpSocket::bind("127.0.0.1:0").unwrap();
                    v4_sender.socket.tx_yolo.set(yolo);
                    assert_raw_os_err(
                        v4_sender
                            .send_to(b"no-failover-slice", &[v6_same_port, v4_recv_addr][..])
                            .await,
                        libc::EAFNOSUPPORT,
                    );

                    v4_sender.socket.tx_yolo.set(yolo);
                    assert_raw_os_err(
                        v4_sender
                            .send_to(b"no-failover-dns", ("dual.test", v4_recv_addr.port()))
                            .await,
                        libc::EAFNOSUPPORT,
                    );

                    v4_sender.socket.tx_yolo.set(yolo);
                    let empty: &[SocketAddr] = &[];
                    let err =
                        assert_io_err_kind(v4_sender.send_to(b"empty", empty).await, io::ErrorKind::InvalidInput);
                    assert_eq!(err.to_string(), "no addresses to send data to");

                    v4_recv
                        .set_read_timeout(Some(Duration::from_millis(50)))
                        .unwrap();
                    let mut probe = [0u8; 64];
                    let probe_err = v4_recv.recv_from(&mut probe).await.expect_err(&format!(
                        "IPv4 receiver unexpectedly received packet after EAFNOSUPPORT (tx_yolo={yolo})"
                    ));
                    assert_eq!(io::Error::from(probe_err).kind(), io::ErrorKind::TimedOut);
                    v4_recv.set_read_timeout(None).unwrap();

                    match UdpSocket::bind("[::1]:0") {
                        Ok(v6_lo_sender) => {
                            v6_lo_sender.socket.tx_yolo.set(yolo);
                            assert_raw_os_err(
                                v6_lo_sender
                                    .send_to(b"v6-lo-to-v4", ("localhost", v4_recv_addr.port()))
                                    .await,
                                libc::ENETUNREACH,
                            );
                        }
                        Err(err) if is_ipv6_unavailable(&err) => {}
                        Err(err) => panic!("unexpected [::1]:0 bind error: {err:?}"),
                    }

                    match UdpSocket::bind("[::]:0") {
                        Ok(dual_sender) => {
                            let is_v6_only = SockRef::from(&dual_sender).only_v6().unwrap_or(true);
                            if !is_v6_only {
                                dual_sender.socket.tx_yolo.set(yolo);
                                let sent = dual_sender
                                    .send_to(b"dual-ok", ("localhost", v4_recv_addr.port()))
                                    .await
                                    .unwrap();
                                assert_eq!(sent, 7);
                                assert!(
                                    dual_sender.socket.tx_yolo.get(),
                                    "successful send_to should leave tx_yolo enabled"
                                );
                                let mut buf = [0u8; 32];
                                let (n, _) = v4_recv.recv_from(&mut buf).await.unwrap();
                                assert_eq!(&buf[..n], b"dual-ok");
                            }
                        }
                        Err(err) if is_ipv6_unavailable(&err) => {}
                        Err(err) => panic!("unexpected [::]:0 bind error: {err:?}"),
                    }
                }

                dns_task.cancel().await;
            });
    }

    /// Regression + Design Guard: verifies `UdpSocket::connect` sequential
    /// mixed-family failover (preserving `peer_lookups() == 0` on subsequent
    /// `peek`/`recv`), last-error ordering while keeping an existing peer intact
    /// on all-fail, empty-address `InvalidInput`, and port-0 disconnect (both
    /// awaited and cancelled after `poll_once`) resetting `connected` so
    /// `recv`/`peek` fail with `ENOTCONN` instead of accepting unrelated peers.
    #[test]
    fn udp_connect_mixed_family_failover_last_error_and_port_zero_disconnect() {
        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        LocalExecutorBuilder::default()
            .dns_config(
                DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(2))
                    .attempts(1)
                    .use_hosts_file(false)
                    .cache_capacity(0),
            )
            .make()
            .unwrap()
            .run(async move {
                let dns_sock = UdpSocket::from(Socket::from(mock_udp));
                let dns_task = crate::spawn_local(async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = dns_sock.recv_from(&mut buf).await else {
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
                            ("dual.test.", RecordType::AAAA) => {
                                resp.add_answer(Record::from_rdata(
                                    q.name,
                                    60,
                                    RData::AAAA(AAAA(Ipv6Addr::LOCALHOST)),
                                ));
                            }
                            ("dual.test.", RecordType::A) => {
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
                        let _ = dns_sock.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                });

                let v4_peer = UdpSocket::bind("127.0.0.1:0").unwrap();
                let v4_peer_addr = v4_peer.local_addr().unwrap();
                let v4_sock = UdpSocket::bind("127.0.0.1:0").unwrap();

                v4_sock
                    .connect(("dual.test", v4_peer_addr.port()))
                    .await
                    .unwrap();
                assert_eq!(v4_sock.peer_addr().unwrap(), v4_peer_addr);
                let lookups_before = crate::sys::test_support::peer_lookups();
                v4_peer
                    .send_to(b"v4-ok", v4_sock.local_addr().unwrap())
                    .await
                    .unwrap();
                let mut buf = [0u8; 32];
                assert_eq!(v4_sock.peek(&mut buf).await.unwrap(), 5);
                assert_eq!(v4_sock.recv(&mut buf).await.unwrap(), 5);
                assert_eq!(&buf[..5], b"v4-ok");
                assert_eq!(crate::sys::test_support::peer_lookups() - lookups_before, 0);

                assert!(!v4_sock.broadcast().unwrap());
                let v6_dummy: SocketAddr = "[::1]:53".parse().unwrap();
                let bcast_addr: SocketAddr = "127.255.255.255:53".parse().unwrap();
                assert_raw_os_err(
                    v4_sock.connect(&[v6_dummy, bcast_addr][..]).await,
                    libc::EACCES,
                );
                assert_raw_os_err(
                    v4_sock.connect(&[bcast_addr, v6_dummy][..]).await,
                    libc::EAFNOSUPPORT,
                );
                let empty: &[SocketAddr] = &[];
                let empty_err =
                    assert_io_err_kind(v4_sock.connect(empty).await, io::ErrorKind::InvalidInput);
                assert_eq!(empty_err.to_string(), "could not resolve to any addresses");
                assert_eq!(v4_sock.peer_addr().unwrap(), v4_peer_addr);
                let lookups_after_fail = crate::sys::test_support::peer_lookups();
                v4_peer
                    .send_to(b"still-connected", v4_sock.local_addr().unwrap())
                    .await
                    .unwrap();
                assert_eq!(v4_sock.recv(&mut buf).await.unwrap(), 15);
                assert_eq!(&buf[..15], b"still-connected");
                assert_eq!(
                    crate::sys::test_support::peer_lookups() - lookups_after_fail,
                    0
                );

                let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
                v4_sock.connect("127.0.0.1:0").await.unwrap();
                assert!(!v4_sock.connected.get());
                stranger
                    .send_to(b"intruder-1", v4_sock.local_addr().unwrap())
                    .await
                    .unwrap();
                assert_raw_os_err(v4_sock.peek(&mut buf).await, libc::ENOTCONN);
                assert_raw_os_err(v4_sock.recv(&mut buf).await, libc::ENOTCONN);
                let (n, from) = v4_sock.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"intruder-1");
                assert_eq!(from, stranger.local_addr().unwrap());

                v4_sock.connect(v4_peer_addr).await.unwrap();
                assert!(v4_sock.connected.get());
                v4_sock
                    .connect(&[v6_dummy, "127.0.0.1:0".parse().unwrap()][..])
                    .await
                    .unwrap();
                assert!(!v4_sock.connected.get());
                assert_raw_os_err(v4_sock.recv(&mut buf).await, libc::ENOTCONN);

                v4_sock.connect(v4_peer_addr).await.unwrap();
                assert!(v4_sock.connected.get());
                let mut port_zero_fut = Box::pin(v4_sock.connect("127.0.0.1:0"));
                let _ = poll_once(&mut port_zero_fut).await;
                assert!(
                    !v4_sock.connected.get(),
                    "port-0 connect must clear cached connected flag before awaiting CQE"
                );
                drop(port_zero_fut);
                Timer::new(Duration::from_millis(10)).await;

                stranger
                    .send_to(b"intruder-2", v4_sock.local_addr().unwrap())
                    .await
                    .unwrap();
                match v4_sock.peer_addr() {
                    Err(err) => {
                        assert_eq!(err.raw_os_error(), Some(libc::ENOTCONN));
                        assert_raw_os_err(v4_sock.peek(&mut buf).await, libc::ENOTCONN);
                        assert_raw_os_err(v4_sock.recv(&mut buf).await, libc::ENOTCONN);
                        let (n, _) = v4_sock.recv_from(&mut buf).await.unwrap();
                        assert_eq!(&buf[..n], b"intruder-2");
                    }
                    Ok(peer) => {
                        assert_eq!(peer, v4_peer_addr);
                        v4_peer
                            .send_to(b"legit-peer", v4_sock.local_addr().unwrap())
                            .await
                            .unwrap();
                        let n = v4_sock.recv(&mut buf).await.unwrap();
                        assert_eq!(&buf[..n], b"legit-peer");
                    }
                }

                match UdpSocket::bind("[::1]:0") {
                    Ok(v6_peer) => {
                        let v6_peer_addr = v6_peer.local_addr().unwrap();
                        let v6_sock = UdpSocket::bind("[::1]:0").unwrap();
                        v6_sock
                            .connect(("localhost", v6_peer_addr.port()))
                            .await
                            .unwrap();
                        assert_eq!(v6_sock.peer_addr().unwrap(), v6_peer_addr);
                        let v6_lookups_before = crate::sys::test_support::peer_lookups();
                        v6_peer
                            .send_to(b"v6-ok", v6_sock.local_addr().unwrap())
                            .await
                            .unwrap();
                        assert_eq!(v6_sock.peek(&mut buf).await.unwrap(), 5);
                        assert_eq!(v6_sock.recv(&mut buf).await.unwrap(), 5);
                        assert_eq!(&buf[..5], b"v6-ok");
                        assert_eq!(
                            crate::sys::test_support::peer_lookups() - v6_lookups_before,
                            0
                        );
                    }
                    Err(err) if is_ipv6_unavailable(&err) => {}
                    Err(err) => panic!("unexpected [::1]:0 bind error: {err:?}"),
                }

                dns_task.cancel().await;
            });
    }

    /// Design Guard: verifies that dropping `UdpSocket::connect` or
    /// `UdpSocket::send_to` futures before their first poll has zero side
    /// effects (leaves `connected` and `tx_yolo` untouched, sends 0 datagrams,
    /// and incurs 0 `peer_lookups()` on subsequent `recv`/`peek`), and that a
    /// failed port-0 `connect` conservatively clears `connected` before
    /// `ensure_connected` self-heals on the next `recv`.
    #[test]
    fn udp_connect_and_send_to_are_lazy_when_dropped_unpolled() {
        test_executor!(async move {
            let (receiver, sender) = connected_pair!();
            assert!(receiver.connected.get());

            let unpolled_connect = receiver.connect("127.0.0.1:0");
            drop(unpolled_connect);
            assert!(
                receiver.connected.get(),
                "unpolled port-0 connect must not clear cached connected flag"
            );

            let lookups_before = crate::sys::test_support::peer_lookups();
            sender.send(b"lazy-ok").await.unwrap();
            let mut buf = [0u8; 32];
            assert_eq!(receiver.peek(&mut buf).await.unwrap(), 7);
            assert_eq!(receiver.recv(&mut buf).await.unwrap(), 7);
            assert_eq!(&buf[..7], b"lazy-ok");
            assert_eq!(crate::sys::test_support::peer_lookups() - lookups_before, 0);

            assert_raw_os_err(receiver.connect("[::1]:0").await, libc::EAFNOSUPPORT);
            assert!(!receiver.connected.get());
            let heal_before = crate::sys::test_support::peer_lookups();
            sender.send(b"healed").await.unwrap();
            assert_eq!(receiver.recv(&mut buf).await.unwrap(), 6);
            assert_eq!(&buf[..6], b"healed");
            assert!(receiver.connected.get());
            assert_eq!(crate::sys::test_support::peer_lookups() - heal_before, 1);

            let target = UdpSocket::bind("127.0.0.1:0").unwrap();
            let target_addr = target.local_addr().unwrap();
            let lazy_sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            for yolo in [true, false] {
                lazy_sender.socket.tx_yolo.set(yolo);
                let unpolled_send = lazy_sender.send_to(b"never-sent", target_addr);
                drop(unpolled_send);
                assert_eq!(
                    lazy_sender.socket.tx_yolo.get(),
                    yolo,
                    "unpolled send_to must not mutate tx_yolo"
                );
            }
            yield_now().await;
            assert!(
                poll_once(Box::pin(target.recv_from(&mut buf)))
                    .await
                    .is_none(),
                "unpolled send_to must transmit zero datagrams"
            );
        });
    }

    /// Regression: verifies that when a sibling caller on a shared
    /// `Rc<UdpSocket>` runs `peek`/`recv` (calling `getpeername` and setting
    /// `connected = true`) while a port-0 `connect` is already in flight,
    /// both completing AND dropping the port-0 `connect` unconditionally clear
    /// `connected` on both the single-address (`UdpConnectFuture::Single`) and
    /// multi-address (`connect_addrs`) paths so subsequent `peek`/`recv` fail
    /// with `ENOTCONN` instead of accepting unrelated datagrams, while
    /// post-completion drop (`UdpConnectFuture::Done`) and multi-address
    /// port-0 failover never clobber a subsequent non-zero `connect`.
    #[test]
    fn udp_port_zero_connect_clears_connected_even_after_inflight_sibling_peek() {
        LocalExecutorBuilder::default()
            .preempt_timer(Duration::from_secs(60))
            .make()
            .unwrap()
            .run(async move {
                let (udp_raw, peer) = connected_pair!();
                let udp = Rc::new(udp_raw);
                let peer_addr = peer.local_addr().unwrap();
                let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
                let port_zero: SocketAddr = "127.0.0.1:0".parse().unwrap();
                let port_zero_pair = [port_zero, port_zero];
                let mut buf = [0u8; 32];

                assert!(udp.connected.get());
                peer.send(b"pre-single").await.unwrap();
                let mut single_fut = Box::pin(udp.connect(port_zero));
                assert!(poll_once(&mut single_fut).await.is_none());
                assert!(!udp.connected.get());

                let sibling = Rc::clone(&udp);
                let sibling_task = crate::spawn_local(async move {
                    let mut sbuf = [0u8; 32];
                    let n = sibling.peek(&mut sbuf).await.unwrap();
                    assert_eq!(&sbuf[..n], b"pre-single");
                    let n = sibling.recv(&mut sbuf).await.unwrap();
                    assert_eq!(&sbuf[..n], b"pre-single");
                });
                sibling_task.await;
                assert!(
                    udp.connected.get(),
                    "sibling peek/recv before port-0 connect completion should re-set connected"
                );

                single_fut.await.unwrap();
                assert!(
                    !udp.connected.get(),
                    "port-0 single-address connect completion must clear connected unconditionally"
                );
                stranger
                    .send_to(b"intruder-single", udp.local_addr().unwrap())
                    .await
                    .unwrap();
                assert_raw_os_err(udp.peek(&mut buf).await, libc::ENOTCONN);
                assert_raw_os_err(udp.recv(&mut buf).await, libc::ENOTCONN);
                let (n, from) = udp.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"intruder-single");
                assert_eq!(from, stranger.local_addr().unwrap());

                udp.connect(peer_addr).await.unwrap();
                assert!(udp.connected.get());
                peer.send(b"pre-multi").await.unwrap();
                let mut multi_fut = Box::pin(udp.connect(&port_zero_pair[..]));
                assert!(poll_once(&mut multi_fut).await.is_none());
                assert!(!udp.connected.get());

                let sibling = Rc::clone(&udp);
                let sibling_task = crate::spawn_local(async move {
                    let mut sbuf = [0u8; 32];
                    let n = sibling.peek(&mut sbuf).await.unwrap();
                    assert_eq!(&sbuf[..n], b"pre-multi");
                    let n = sibling.recv(&mut sbuf).await.unwrap();
                    assert_eq!(&sbuf[..n], b"pre-multi");
                });
                sibling_task.await;
                assert!(
                    udp.connected.get(),
                    "sibling peek/recv before multi-address port-0 connect completion should re-set connected"
                );

                multi_fut.await.unwrap();
                assert!(
                    !udp.connected.get(),
                    "port-0 multi-address connect completion must clear connected unconditionally"
                );
                stranger
                    .send_to(b"intruder-multi", udp.local_addr().unwrap())
                    .await
                    .unwrap();
                assert_raw_os_err(udp.peek(&mut buf).await, libc::ENOTCONN);
                assert_raw_os_err(udp.recv(&mut buf).await, libc::ENOTCONN);
                let (n, from) = udp.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"intruder-multi");
                assert_eq!(from, stranger.local_addr().unwrap());

                udp.connect(peer_addr).await.unwrap();
                assert!(udp.connected.get());
                peer.send(b"pre-drop-single").await.unwrap();
                let mut single_drop_fut = Box::pin(udp.connect("127.0.0.1:0"));
                assert!(poll_once(&mut single_drop_fut).await.is_none());
                assert!(!udp.connected.get());

                let sibling = Rc::clone(&udp);
                let sibling_task = crate::spawn_local(async move {
                    let mut sbuf = [0u8; 32];
                    let n = sibling.peek(&mut sbuf).await.unwrap();
                    assert_eq!(&sbuf[..n], b"pre-drop-single");
                    let n = sibling.recv(&mut sbuf).await.unwrap();
                    assert_eq!(&sbuf[..n], b"pre-drop-single");
                });
                sibling_task.await;
                assert!(
                    udp.connected.get(),
                    "sibling peek/recv should re-set connected before single-address drop"
                );
                Timer::new(Duration::from_millis(1)).await;
                assert!(
                    udp.connected.get(),
                    "connected remains true while single_drop_fut is unpolled after dispatch"
                );
                assert_raw_os_err(udp.peer_addr(), libc::ENOTCONN);
                drop(single_drop_fut);
                assert!(
                    !udp.connected.get(),
                    "dropping in-flight single-address port-0 connect must immediately clear connected"
                );
                Timer::new(Duration::from_millis(1)).await;
                stranger
                    .send_to(b"intruder-drop-single", udp.local_addr().unwrap())
                    .await
                    .unwrap();
                assert_raw_os_err(udp.peek(&mut buf).await, libc::ENOTCONN);
                assert_raw_os_err(udp.recv(&mut buf).await, libc::ENOTCONN);
                let (n, from) = udp.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"intruder-drop-single");
                assert_eq!(from, stranger.local_addr().unwrap());

                udp.connect(peer_addr).await.unwrap();
                assert!(udp.connected.get());
                peer.send(b"pre-drop-multi").await.unwrap();
                let mut multi_drop_fut = Box::pin(udp.connect(&port_zero_pair[..]));
                assert!(poll_once(&mut multi_drop_fut).await.is_none());
                assert!(!udp.connected.get());

                let sibling = Rc::clone(&udp);
                let sibling_task = crate::spawn_local(async move {
                    let mut sbuf = [0u8; 32];
                    let n = sibling.peek(&mut sbuf).await.unwrap();
                    assert_eq!(&sbuf[..n], b"pre-drop-multi");
                    let n = sibling.recv(&mut sbuf).await.unwrap();
                    assert_eq!(&sbuf[..n], b"pre-drop-multi");
                });
                sibling_task.await;
                assert!(
                    udp.connected.get(),
                    "sibling peek/recv should re-set connected before multi-address drop"
                );
                Timer::new(Duration::from_millis(1)).await;
                assert!(
                    udp.connected.get(),
                    "connected remains true while multi_drop_fut is unpolled after dispatch"
                );
                assert_raw_os_err(udp.peer_addr(), libc::ENOTCONN);
                drop(multi_drop_fut);
                assert!(
                    !udp.connected.get(),
                    "dropping in-flight multi-address port-0 connect must immediately clear connected"
                );
                Timer::new(Duration::from_millis(1)).await;
                stranger
                    .send_to(b"intruder-drop-multi", udp.local_addr().unwrap())
                    .await
                    .unwrap();
                assert_raw_os_err(udp.peek(&mut buf).await, libc::ENOTCONN);
                assert_raw_os_err(udp.recv(&mut buf).await, libc::ENOTCONN);
                let (n, from) = udp.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"intruder-drop-multi");
                assert_eq!(from, stranger.local_addr().unwrap());

                udp.connect(peer_addr).await.unwrap();
                assert!(udp.connected.get());
                let mut completed_zero = udp.prepare_connect(port_zero);
                (&mut completed_zero).await.unwrap();
                assert!(!udp.connected.get());
                udp.connect(peer_addr).await.unwrap();
                assert!(udp.connected.get());
                drop(completed_zero);
                assert!(
                    udp.connected.get(),
                    "dropping a completed port-0 UdpConnectFuture must not clobber a later connect"
                );

                let v6_zero_then_peer = ["[::1]:0".parse().unwrap(), peer_addr];
                udp.connect(&v6_zero_then_peer[..]).await.unwrap();
                assert!(
                    udp.connected.get(),
                    "failed port-0 attempt in connect_addrs must not clear connected after succeeding non-zero fallback"
                );

                let mut enqueued_drop = Box::pin(udp.connect("127.0.0.1:0"));
                assert!(poll_once(&mut enqueued_drop).await.is_none());
                assert!(!udp.connected.get());
                udp.ensure_connected().unwrap();
                assert!(udp.connected.get());
                drop(enqueued_drop);
                assert!(!udp.connected.get());
                Timer::new(Duration::from_millis(1)).await;
                peer.send(b"self-heal").await.unwrap();
                let n = udp.recv(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"self-heal");
                assert!(udp.connected.get());
            });
    }

    /// Regression: verifies that an earlier non-zero `connect` future whose
    /// kernel completion is already buffered in its `Source` cannot restore
    /// `connected = true` when polled after a subsequent port-0 `connect`
    /// (whether awaited or dropped after dispatch) across both single-address
    /// and multi-address paths.
    #[test]
    fn udp_stale_nonzero_connect_cannot_restore_connected_after_port_zero() {
        LocalExecutorBuilder::default()
            .preempt_timer(Duration::from_secs(60))
            .make()
            .unwrap()
            .run(async move {
                let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
                let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
                let peer_addr = peer.local_addr().unwrap();
                let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
                let port_zero: SocketAddr = "127.0.0.1:0".parse().unwrap();
                let port_zero_pair = [port_zero, port_zero];
                let peer_pair = [peer_addr, peer_addr];
                let mut buf = [0u8; 32];

                let mut stale_single_1 = Box::pin(udp.connect(peer_addr));
                assert!(poll_once(&mut stale_single_1).await.is_none());
                Timer::new(Duration::from_millis(1)).await;
                assert_eq!(udp.peer_addr().unwrap(), peer_addr);

                udp.connect(port_zero).await.unwrap();
                assert!(!udp.connected.get());
                stale_single_1.await.unwrap();
                assert!(
                    !udp.connected.get(),
                    "stale single-address connect must not restore connected after awaited port-0 connect"
                );
                stranger
                    .send_to(b"stale-s1", udp.local_addr().unwrap())
                    .await
                    .unwrap();
                assert_raw_os_err(udp.peek(&mut buf).await, libc::ENOTCONN);
                assert_raw_os_err(udp.recv(&mut buf).await, libc::ENOTCONN);
                let (n, _) = udp.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"stale-s1");

                let mut stale_single_2 = Box::pin(udp.connect(peer_addr));
                assert!(poll_once(&mut stale_single_2).await.is_none());
                Timer::new(Duration::from_millis(1)).await;
                assert_eq!(udp.peer_addr().unwrap(), peer_addr);

                let mut drop_zero_single = Box::pin(udp.connect("127.0.0.1:0"));
                assert!(poll_once(&mut drop_zero_single).await.is_none());
                Timer::new(Duration::from_millis(1)).await;
                assert_raw_os_err(udp.peer_addr(), libc::ENOTCONN);
                drop(drop_zero_single);
                assert!(!udp.connected.get());

                stale_single_2.await.unwrap();
                assert!(
                    !udp.connected.get(),
                    "stale single-address connect must not restore connected after dropped port-0 connect"
                );
                stranger
                    .send_to(b"stale-s2", udp.local_addr().unwrap())
                    .await
                    .unwrap();
                assert_raw_os_err(udp.peek(&mut buf).await, libc::ENOTCONN);
                assert_raw_os_err(udp.recv(&mut buf).await, libc::ENOTCONN);
                let (n, _) = udp.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"stale-s2");

                let mut stale_multi_1 = Box::pin(udp.connect(&peer_pair[..]));
                assert!(poll_once(&mut stale_multi_1).await.is_none());
                Timer::new(Duration::from_millis(1)).await;
                assert_eq!(udp.peer_addr().unwrap(), peer_addr);

                udp.connect(&port_zero_pair[..]).await.unwrap();
                assert!(!udp.connected.get());
                stale_multi_1.await.unwrap();
                assert!(
                    !udp.connected.get(),
                    "stale multi-address connect must not restore connected after awaited port-0 connect"
                );
                stranger
                    .send_to(b"stale-m1", udp.local_addr().unwrap())
                    .await
                    .unwrap();
                assert_raw_os_err(udp.peek(&mut buf).await, libc::ENOTCONN);
                assert_raw_os_err(udp.recv(&mut buf).await, libc::ENOTCONN);
                let (n, _) = udp.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"stale-m1");

                let mut stale_multi_2 = Box::pin(udp.connect(&peer_pair[..]));
                assert!(poll_once(&mut stale_multi_2).await.is_none());
                Timer::new(Duration::from_millis(1)).await;
                assert_eq!(udp.peer_addr().unwrap(), peer_addr);

                let mut drop_zero_multi = Box::pin(udp.connect(&port_zero_pair[..]));
                assert!(poll_once(&mut drop_zero_multi).await.is_none());
                Timer::new(Duration::from_millis(1)).await;
                assert_raw_os_err(udp.peer_addr(), libc::ENOTCONN);
                drop(drop_zero_multi);
                assert!(!udp.connected.get());

                stale_multi_2.await.unwrap();
                assert!(
                    !udp.connected.get(),
                    "stale multi-address connect must not restore connected after dropped port-0 connect"
                );
                stranger
                    .send_to(b"stale-m2", udp.local_addr().unwrap())
                    .await
                    .unwrap();
                assert_raw_os_err(udp.peek(&mut buf).await, libc::ENOTCONN);
                assert_raw_os_err(udp.recv(&mut buf).await, libc::ENOTCONN);
                let (n, _) = udp.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"stale-m2");
            });
    }

    /// Regression: verifies `UdpSocket::send_to` with a 10-element
    /// `&[SocketAddr]` slice (and `&&[SocketAddr]`) delivers to `addrs[0]`
    /// via the zero-allocation `resolve_first` path without sending to
    /// subsequent entries, and that an empty `&[][..]` slice returns
    /// `InvalidInput`.
    #[test]
    fn udp_send_to_large_slice_uses_first_addr_and_empty_slice_errors() {
        test_executor!(async move {
            let first_recv = UdpSocket::bind("127.0.0.1:0").unwrap();
            let second_recv = UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut addrs = Vec::with_capacity(10);
            addrs.push(first_recv.local_addr().unwrap());
            addrs.push(second_recv.local_addr().unwrap());
            for i in 0..8u16 {
                addrs.push(SocketAddr::V4(SocketAddrV4::new(
                    Ipv4Addr::LOCALHOST,
                    9100 + i,
                )));
            }
            assert_eq!(addrs.len(), 10);

            let slice: &[SocketAddr] = &addrs;
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut buf = [0u8; 32];

            for yolo in [true, false] {
                sender.socket.tx_yolo.set(yolo);
                assert_eq!(sender.send_to(b"slice-10", slice).await.unwrap(), 8);
                let (n, from) = first_recv.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"slice-10");
                assert_eq!(from, sender.local_addr().unwrap());

                sender.socket.tx_yolo.set(yolo);
                let slice_ref: &&[SocketAddr] = &slice;
                assert_eq!(sender.send_to(b"slice-ref", slice_ref).await.unwrap(), 9);
                let (n, from) = first_recv.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"slice-ref");
                assert_eq!(from, sender.local_addr().unwrap());
            }

            second_recv
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            let err = second_recv
                .recv_from(&mut buf)
                .await
                .expect_err("send_to must only send to addrs[0]");
            assert_eq!(io::Error::from(err).kind(), io::ErrorKind::TimedOut);

            let empty: &[SocketAddr] = &[];
            let err = assert_io_err_kind(
                sender.send_to(b"empty", empty).await,
                io::ErrorKind::InvalidInput,
            );
            assert_eq!(err.to_string(), "no addresses to send data to");
        });
    }

    /// Design Guard: verifies concurrent `&self` callers sharing
    /// `Rc<UdpSocket>` coalesce onto a single in-flight DNS lookup and that
    /// dropping one caller mid-DNS still lets the sibling caller succeed.
    #[test]
    fn udp_concurrent_shared_socket_singleflight_and_partial_cancel() {
        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        LocalExecutorBuilder::default()
            .dns_config(
                DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(5))
                    .attempts(1)
                    .use_hosts_file(false)
                    .cache_capacity(0),
            )
            .make()
            .unwrap()
            .run(async move {
                let dns_sock = Rc::new(UdpSocket::from(Socket::from(mock_udp)));
                let dns_queries = Rc::new(Cell::new(0usize));
                let sf_release = Rc::new(Cell::new(false));
                let both_release = Rc::new(Cell::new(false));
                let dns_task = crate::spawn_local({
                    let dns_sock = Rc::clone(&dns_sock);
                    let dns_queries = Rc::clone(&dns_queries);
                    let sf_release = Rc::clone(&sf_release);
                    let both_release = Rc::clone(&both_release);
                    async move {
                        let mut buf = [0u8; 2048];
                        loop {
                            let Ok((n, peer)) = dns_sock.recv_from(&mut buf).await else {
                                break;
                            };
                            let Ok(req) = Message::from_vec(&buf[..n]) else {
                                continue;
                            };
                            dns_queries.set(dns_queries.get() + 1);
                            let reply_sock = Rc::clone(&dns_sock);
                            let sf_release = Rc::clone(&sf_release);
                            let both_release = Rc::clone(&both_release);
                            crate::spawn_local(async move {
                                let q = req.queries[0].clone();
                                let qname = q.name.to_ascii().to_ascii_lowercase();
                                if qname == "shared-sf.test." {
                                    while !sf_release.get() {
                                        Timer::new(Duration::from_millis(2)).await;
                                    }
                                } else if qname == "shared-both.test." {
                                    while !both_release.get() {
                                        Timer::new(Duration::from_millis(2)).await;
                                    }
                                }
                                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                                resp.add_query(q.clone());
                                match (qname.as_str(), q.query_type) {
                                    ("shared-sf.test.", RecordType::A)
                                    | ("shared-both.test.", RecordType::A) => {
                                        resp.add_answer(Record::from_rdata(
                                            q.name,
                                            60,
                                            RData::A(A(Ipv4Addr::LOCALHOST)),
                                        ));
                                    }
                                    ("shared-sf.test.", RecordType::AAAA)
                                    | ("shared-both.test.", RecordType::AAAA) => {
                                        resp.add_authority(make_test_soa("test."));
                                    }
                                    _ => {
                                        resp.metadata.response_code = ResponseCode::NXDomain;
                                    }
                                }
                                let _ = reply_sock.send_to(&resp.to_vec().unwrap(), peer).await;
                            })
                            .detach();
                        }
                    }
                });

                let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
                let recv_port = receiver.local_addr().unwrap().port();
                let sender = Rc::new(UdpSocket::bind("127.0.0.1:0").unwrap());

                let t1 = crate::spawn_local({
                    let sender = Rc::clone(&sender);
                    async move { sender.send_to(b"one", ("shared-sf.test", recv_port)).await }
                });
                let t2 = crate::spawn_local({
                    let sender = Rc::clone(&sender);
                    async move { sender.send_to(b"two", ("shared-sf.test", recv_port)).await }
                });

                let wait_dl = Instant::now() + Duration::from_secs(3);
                while dns_queries.get() < 2 {
                    assert!(Instant::now() < wait_dl, "DNS queries never arrived");
                    Timer::new(Duration::from_millis(2)).await;
                }
                yield_now().await;
                assert!(
                    t1.cancel().await.is_none(),
                    "t1 must be cancelled mid-DNS before release gate opens"
                );
                sf_release.set(true);

                assert_eq!(t2.await.unwrap(), 3);
                assert_eq!(
                    dns_queries.get(),
                    2,
                    "concurrent callers must coalesce onto 1 A + 1 AAAA singleflight lookup"
                );
                let mut buf = [0u8; 32];
                let (n, _) = receiver.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"two");

                let before = dns_queries.get();
                let a = crate::spawn_local({
                    let sender = Rc::clone(&sender);
                    async move {
                        sender
                            .send_to(b"aaa", ("shared-both.test", recv_port))
                            .await
                    }
                });
                let b = crate::spawn_local({
                    let sender = Rc::clone(&sender);
                    async move {
                        sender
                            .send_to(b"bbb", ("shared-both.test", recv_port))
                            .await
                    }
                });
                let wait_dl2 = Instant::now() + Duration::from_secs(3);
                while dns_queries.get() < before + 2 {
                    assert!(Instant::now() < wait_dl2, "DNS queries never arrived");
                    Timer::new(Duration::from_millis(2)).await;
                }
                yield_now().await;
                both_release.set(true);
                assert_eq!(a.await.unwrap(), 3);
                assert_eq!(b.await.unwrap(), 3);
                assert_eq!(
                    dns_queries.get() - before,
                    2,
                    "both concurrent callers must share one A + one AAAA lookup"
                );
                let mut received = Vec::new();
                for _ in 0..2 {
                    let (n, _) = receiver.recv_from(&mut buf).await.unwrap();
                    received.push(buf[..n].to_vec());
                }
                received.sort();
                assert_eq!(received, vec![b"aaa".to_vec(), b"bbb".to_vec()]);

                dns_task.cancel().await;
            });
    }

    /// Regression: verifies sync multi-address `bind` failover across
    /// `TcpListener::bind`, `TcpListenerBuilder::bind` (preserving
    /// `reuse_port(false)`, `keepalive`, and `backlog`), and `UdpSocket::bind`
    /// (preserving port-0 post-bind `SO_REUSEPORT`), plus last-error ordering,
    /// empty-slice `InvalidInput`, and pre-validation of invalid `keepalive`.
    #[test]
    fn sync_multi_address_bind_failover_options_and_last_error() {
        test_executor!(async move {
            let tcp_holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let occupied_tcp = tcp_holder.local_addr().unwrap();
            let udp_holder = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let occupied_udp = udp_holder.local_addr().unwrap();
            let free_v4: SocketAddr = "127.0.0.1:0".parse().unwrap();

            let tcp_default = TcpListener::bind(&[occupied_tcp, free_v4][..]).unwrap();
            assert_ne!(tcp_default.local_addr().unwrap(), occupied_tcp);
            assert!(SockRef::from(&tcp_default).reuse_port().unwrap());
            assert!(SockRef::from(&tcp_default).reuse_address().unwrap());

            let ka = TcpKeepalive::new()
                .with_time(Duration::from_secs(30))
                .with_interval(Duration::from_secs(5))
                .with_retries(3);
            let tcp_built = TcpListenerBuilder::new()
                .reuse_port(false)
                .keepalive(Some(ka))
                .backlog(37)
                .bind(&[occupied_tcp, free_v4][..])
                .unwrap();
            assert_ne!(tcp_built.local_addr().unwrap(), occupied_tcp);
            assert!(!SockRef::from(&tcp_built).reuse_port().unwrap());
            assert_eq!(tcp_built.keepalive().unwrap(), Some(ka));

            let udp_bound = UdpSocket::bind(&[occupied_udp, free_v4][..]).unwrap();
            let udp_bound_addr = udp_bound.local_addr().unwrap();
            assert_ne!(udp_bound_addr, occupied_udp);
            assert_ne!(udp_bound_addr.port(), 0);
            assert!(SockRef::from(&udp_bound).reuse_port().unwrap());
            let udp_second = UdpSocket::bind(udp_bound_addr).unwrap();
            assert_eq!(udp_second.local_addr().unwrap(), udp_bound_addr);

            let empty: &[SocketAddr] = &[];
            let e_tcp = assert_io_err_kind(TcpListener::bind(empty), io::ErrorKind::InvalidInput);
            assert_eq!(e_tcp.to_string(), "could not resolve to any addresses");
            let e_builder = assert_io_err_kind(
                TcpListenerBuilder::new().bind(empty),
                io::ErrorKind::InvalidInput,
            );
            assert_eq!(e_builder.to_string(), "could not resolve to any addresses");
            let e_udp = assert_io_err_kind(UdpSocket::bind(empty), io::ErrorKind::InvalidInput);
            assert_eq!(e_udp.to_string(), "could not resolve to any addresses");

            let bad_ka = TcpKeepalive::new().with_retries(0);
            let bad_ka_err = assert_io_err_kind(
                TcpListenerBuilder::new()
                    .keepalive(Some(bad_ka))
                    .bind(empty),
                io::ErrorKind::InvalidInput,
            );
            assert!(
                bad_ka_err.to_string().contains("keepalive"),
                "expected keepalive validation error before empty-address error, got: {bad_ka_err}"
            );

            let unavail: SocketAddr = "[::2]:0".parse().unwrap();
            if std::net::TcpListener::bind(unavail)
                .err()
                .and_then(|e| e.raw_os_error())
                == Some(libc::EADDRNOTAVAIL)
            {
                assert_raw_os_err(
                    TcpListener::bind(&[unavail, occupied_tcp][..]),
                    libc::EADDRINUSE,
                );
                assert_raw_os_err(
                    TcpListener::bind(&[occupied_tcp, unavail][..]),
                    libc::EADDRNOTAVAIL,
                );
                assert_raw_os_err(
                    TcpListenerBuilder::new()
                        .reuse_port(false)
                        .bind(&[unavail, occupied_tcp][..]),
                    libc::EADDRINUSE,
                );
                assert_raw_os_err(
                    TcpListenerBuilder::new()
                        .reuse_port(false)
                        .bind(&[occupied_tcp, unavail][..]),
                    libc::EADDRNOTAVAIL,
                );
                assert_raw_os_err(
                    UdpSocket::bind(&[unavail, occupied_udp][..]),
                    libc::EADDRINUSE,
                );
                assert_raw_os_err(
                    UdpSocket::bind(&[occupied_udp, unavail][..]),
                    libc::EADDRNOTAVAIL,
                );
            }
        });
    }

    /// Design Guard: verifies all 13 `glommio::net::ToSocketAddrs`
    /// implementations (including `(&String, u16)` and scoped IPv6 literals)
    /// and hostile input rejections (`InvalidInput` for UTF-8/NUL/unbracketed
    /// IPv6/WHATWG numeric IPv4) on both `UdpSocket::connect` and
    /// `UdpSocket::send_to`.
    #[test]
    fn udp_to_socket_addrs_type_parity_and_hostile_inputs() {
        let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_udp.local_addr().unwrap();

        LocalExecutorBuilder::default()
            .dns_config(
                DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_secs(2))
                    .attempts(1)
                    .use_hosts_file(false)
                    .cache_capacity(0),
            )
            .make()
            .unwrap()
            .run(async move {
                let dns_sock = UdpSocket::from(Socket::from(mock_udp));
                let dns_queries = Rc::new(Cell::new(0usize));
                let dns_task = crate::spawn_local({
                    let dns_queries = Rc::clone(&dns_queries);
                    async move {
                        let mut buf = [0u8; 2048];
                        loop {
                            let Ok((n, peer)) = dns_sock.recv_from(&mut buf).await else {
                                break;
                            };
                            let Ok(req) = Message::from_vec(&buf[..n]) else {
                                continue;
                            };
                            dns_queries.set(dns_queries.get() + 1);
                            let q = req.queries[0].clone();
                            let mut resp = Message::response(req.metadata.id, OpCode::Query);
                            resp.add_query(q);
                            resp.metadata.response_code = ResponseCode::NXDomain;
                            let _ = dns_sock.send_to(&resp.to_vec().unwrap(), peer).await;
                        }
                    }
                });

                let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
                let addr = receiver.local_addr().unwrap();
                let port = addr.port();
                let v4_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
                let addr_string = format!("127.0.0.1:{port}");
                let host_string = String::from("127.0.0.1");
                let addr_slice: &[SocketAddr] = &[addr];

                let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
                let receiver_ref = &receiver;
                let check_v4 = |payload: &'static [u8]| async move {
                    let mut buf = [0u8; 32];
                    let (n, _) = receiver_ref.recv_from(&mut buf).await.unwrap();
                    assert_eq!(&buf[..n], payload);
                };

                sender.send_to(b"01", addr).await.unwrap();
                check_v4(b"01").await;
                sender.connect(addr).await.unwrap();

                sender.send_to(b"02", v4_addr).await.unwrap();
                check_v4(b"02").await;
                sender.connect(v4_addr).await.unwrap();

                sender
                    .send_to(b"03", (IpAddr::V4(Ipv4Addr::LOCALHOST), port))
                    .await
                    .unwrap();
                check_v4(b"03").await;
                sender
                    .connect((IpAddr::V4(Ipv4Addr::LOCALHOST), port))
                    .await
                    .unwrap();

                sender
                    .send_to(b"04", (Ipv4Addr::LOCALHOST, port))
                    .await
                    .unwrap();
                check_v4(b"04").await;
                sender.connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();

                sender.send_to(b"05", addr_slice).await.unwrap();
                check_v4(b"05").await;
                sender.connect(addr_slice).await.unwrap();

                sender.send_to(b"06", addr_string.as_str()).await.unwrap();
                check_v4(b"06").await;
                sender.connect(addr_string.as_str()).await.unwrap();

                sender.send_to(b"07", addr_string.clone()).await.unwrap();
                check_v4(b"07").await;
                sender.connect(addr_string.clone()).await.unwrap();

                sender.send_to(b"08", ("127.0.0.1", port)).await.unwrap();
                check_v4(b"08").await;
                sender.connect(("127.0.0.1", port)).await.unwrap();

                sender
                    .send_to(b"09", (host_string.clone(), port))
                    .await
                    .unwrap();
                check_v4(b"09").await;
                sender.connect((host_string.clone(), port)).await.unwrap();

                sender.send_to(b"10", (&host_string, port)).await.unwrap();
                check_v4(b"10").await;
                sender.connect((&host_string, port)).await.unwrap();

                sender.send_to(b"11", &addr).await.unwrap();
                check_v4(b"11").await;
                sender.connect(&addr).await.unwrap();

                match UdpSocket::bind("[::1]:0") {
                    Ok(v6_recv) => {
                        let v6_addr = v6_recv.local_addr().unwrap();
                        let v6_port = v6_addr.port();
                        let v6_sa = SocketAddrV6::new(Ipv6Addr::LOCALHOST, v6_port, 0, 0);
                        let v6_sender = UdpSocket::bind("[::1]:0").unwrap();
                        let mut buf = [0u8; 32];

                        v6_sender.send_to(b"12", v6_sa).await.unwrap();
                        let (n, _) = v6_recv.recv_from(&mut buf).await.unwrap();
                        assert_eq!(&buf[..n], b"12");
                        v6_sender.connect(v6_sa).await.unwrap();

                        v6_sender
                            .send_to(b"13", (Ipv6Addr::LOCALHOST, v6_port))
                            .await
                            .unwrap();
                        let (n, _) = v6_recv.recv_from(&mut buf).await.unwrap();
                        assert_eq!(&buf[..n], b"13");
                        v6_sender
                            .connect((Ipv6Addr::LOCALHOST, v6_port))
                            .await
                            .unwrap();

                        let scoped = format!("[fe80::1%lo]:{v6_port}");
                        if let Err(GlommioError::IoError(err)) =
                            v6_sender.connect(scoped.as_str()).await
                        {
                            assert_ne!(
                                err.kind(),
                                io::ErrorKind::InvalidInput,
                                "valid scoped IPv6 literal must parse without InvalidInput: {err:?}"
                            );
                        }
                        if let Err(GlommioError::IoError(err)) =
                            v6_sender.send_to(b"sc", scoped.as_str()).await
                        {
                            assert_ne!(
                                err.kind(),
                                io::ErrorKind::InvalidInput,
                                "valid scoped IPv6 literal must parse without InvalidInput: {err:?}"
                            );
                        }
                    }
                    Err(err) if is_ipv6_unavailable(&err) => {}
                    Err(err) => panic!("unexpected [::1]:0 bind error: {err:?}"),
                }

                sender
                    .send_to(b"idn-lo", ("日本語.localhost", port))
                    .await
                    .unwrap();
                check_v4(b"idn-lo").await;
                sender.connect(("日本語.localhost", port)).await.unwrap();
                assert_eq!(
                    dns_queries.get(),
                    0,
                    "typed literals and RFC 6761 *.localhost must issue 0 DNS queries"
                );

                for bad_str in [
                    "",
                    "no-port-here",
                    "127.0.0.1:abc",
                    "bad\0host:80",
                    "::1",
                    "::1:80",
                    "127.1:80",
                    "0x7f.0.0.1:80",
                    "[fe80::1%nonexistent_iface_xyz]:80",
                ] {
                    assert_io_err_kind(sender.connect(bad_str).await, io::ErrorKind::InvalidInput);
                    assert_io_err_kind(
                        sender.send_to(b"x", bad_str).await,
                        io::ErrorKind::InvalidInput,
                    );
                }
                for bad_host in ["", "bad\0host", "[::1]", ":::1", "127.1", "0x7f.0.0.1"] {
                    assert_io_err_kind(
                        sender.connect((bad_host, 80)).await,
                        io::ErrorKind::InvalidInput,
                    );
                    assert_io_err_kind(
                        sender.send_to(b"x", (bad_host, 80)).await,
                        io::ErrorKind::InvalidInput,
                    );
                }
                assert_eq!(
                    dns_queries.get(),
                    0,
                    "hostile inputs must fail locally with 0 DNS queries"
                );

                let utf8_connect =
                    assert_io_err_kind(sender.connect("日本語.jp:80").await, io::ErrorKind::Other);
                assert_eq!(
                    utf8_connect
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<DnsError>()),
                    Some(&DnsError::NoRecords)
                );
                let utf8_send = assert_io_err_kind(
                    sender.send_to(b"x", ("münchen.de", 80)).await,
                    io::ErrorKind::Other,
                );
                assert_eq!(
                    utf8_send
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<DnsError>()),
                    Some(&DnsError::NoRecords)
                );
                assert!(dns_queries.get() >= 2);

                dns_task.cancel().await;
            });
    }

    /// Design Guard: verifies that boxing the cold multi-address and hostname
    /// paths keeps `UdpSocket::connect` and `UdpSocket::send_to` futures
    /// compact on the stack.
    #[test]
    fn udp_connect_and_send_to_future_sizes_stay_compact() {
        test_executor!(async move {
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr: SocketAddr = "127.0.0.1:80".parse().unwrap();
            let buf = [0u8; 8];

            let f_connect_addr = udp.connect(addr);
            let f_connect_str = udp.connect("127.0.0.1:80");
            let f_send_to_addr = udp.send_to(&buf, addr);
            let f_send_to_str = udp.send_to(&buf, "127.0.0.1:80");

            let sz_connect_addr = std::mem::size_of_val(&f_connect_addr);
            let sz_connect_str = std::mem::size_of_val(&f_connect_str);
            let sz_send_to_addr = std::mem::size_of_val(&f_send_to_addr);
            let sz_send_to_str = std::mem::size_of_val(&f_send_to_str);

            println!(
                "UDP future sizes: connect(SocketAddr)={sz_connect_addr}, connect(&str)={sz_connect_str}, send_to(SocketAddr)={sz_send_to_addr}, send_to(&str)={sz_send_to_str}"
            );

            assert!(
                sz_connect_addr <= 128,
                "UdpSocket::connect(SocketAddr) future grew to {sz_connect_addr} bytes"
            );
            assert!(
                sz_connect_str <= 128,
                "UdpSocket::connect(&str) future grew to {sz_connect_str} bytes"
            );
            assert!(
                sz_send_to_addr <= 256,
                "UdpSocket::send_to(SocketAddr) future grew to {sz_send_to_addr} bytes"
            );
            assert!(
                sz_send_to_str <= 256,
                "UdpSocket::send_to(&str) future grew to {sz_send_to_str} bytes"
            );
        });
    }

    #[cfg(not(miri))]
    rusty_fork_test! {
        /// Design Guard: verifies that dropping 64 `UdpSocket::connect` and
        /// `UdpSocket::send_to` (`tx_yolo = false`) futures mid-DNS and
        /// mid-ring leaves the socket FD valid and returns open FDs to
        /// baseline without leaking descriptors.
        #[test]
        fn udp_mid_dns_and_mid_ring_cancellation_keeps_fd_valid_and_leak_free() {
            let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let mock_addr = mock_udp.local_addr().unwrap();

            LocalExecutorBuilder::default()
                .dns_config(
                    DnsConfig::custom([mock_addr])
                        .timeout(Duration::from_secs(5))
                        .attempts(1)
                        .use_hosts_file(false)
                        .cache_capacity(0),
                )
                .make()
                .unwrap()
                .run(async move {
                    let dns_sock = UdpSocket::from(Socket::from(mock_udp));
                    let dns_task = crate::spawn_local(async move {
                        let mut buf = [0u8; 2048];
                        loop {
                            let Ok((n, peer)) = dns_sock.recv_from(&mut buf).await else {
                                break;
                            };
                            let Ok(req) = Message::from_vec(&buf[..n]) else {
                                continue;
                            };
                            let q = req.queries[0].clone();
                            let qname = q.name.to_ascii().to_ascii_lowercase();
                            if qname == "warmup.test." {
                                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                                resp.add_query(q.clone());
                                if q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name,
                                        60,
                                        RData::A(A(Ipv4Addr::LOCALHOST)),
                                    ));
                                }
                                let _ = dns_sock.send_to(&resp.to_vec().unwrap(), peer).await;
                            }
                        }
                    });

                    let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
                    let recv_addr = receiver.local_addr().unwrap();
                    let udp = Rc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                    let orig_fd = udp.as_raw_fd();

                    udp.send_to(b"warm", ("warmup.test", recv_addr.port()))
                        .await
                        .unwrap();
                    let mut buf = [0u8; 32];
                    let _ = receiver.recv_from(&mut buf).await.unwrap();

                    Timer::new(Duration::from_millis(20)).await;
                    let baseline_fds = count_open_fds();

                    for i in 0..64usize {
                        let host = format!("cancel-dns-{i}.test");
                        let mut c_fut = Box::pin(udp.connect((host.as_str(), recv_addr.port())));
                        assert!(poll_once(&mut c_fut).await.is_none());
                        drop(c_fut);

                        let mut s_fut = Box::pin(udp.send_to(b"drop", (host.as_str(), recv_addr.port())));
                        assert!(poll_once(&mut s_fut).await.is_none());
                        drop(s_fut);
                    }

                    for i in 0..8usize {
                        let host = format!("cancel-inflight-{i}.test");
                        let u1 = Rc::clone(&udp);
                        let h1 = host.clone();
                        let t1 = crate::spawn_local(async move {
                            let _ = u1.connect((h1.as_str(), recv_addr.port())).await;
                        });
                        let u2 = Rc::clone(&udp);
                        let t2 = crate::spawn_local(async move {
                            let _ = u2.send_to(b"drop", (host.as_str(), recv_addr.port())).await;
                        });
                        Timer::new(Duration::from_millis(5)).await;
                        t1.cancel().await;
                        t2.cancel().await;
                    }

                    for _ in 0..32 {
                        let mut c_fut = Box::pin(udp.connect(recv_addr));
                        assert!(poll_once(&mut c_fut).await.is_none());
                        drop(c_fut);

                        udp.socket.tx_yolo.set(false);
                        let mut s_fut = Box::pin(udp.send_to(b"ring-drop", recv_addr));
                        let _ = poll_once(&mut s_fut).await;
                        drop(s_fut);
                    }

                    let mut submitted_connect = udp.prepare_connect(recv_addr);
                    assert!(poll_once(&mut submitted_connect).await.is_none());
                    assert!(matches!(
                        &submitted_connect,
                        UdpConnectFuture::Single { source, .. }
                            if matches!(
                                source.inner.borrow().enqueued.as_ref().map(|e| e.status),
                                Some(crate::sys::source::EnqueuedStatus::Enqueued)
                            )
                    ));
                    Timer::new(Duration::from_millis(1)).await;
                    assert!(
                        matches!(
                            &submitted_connect,
                            UdpConnectFuture::Single { source, .. }
                                if !matches!(
                                    source.inner.borrow().enqueued.as_ref().map(|e| e.status),
                                    Some(crate::sys::source::EnqueuedStatus::Enqueued)
                                )
                        ),
                        "connect SQE must have been submitted to io_uring before drop"
                    );
                    drop(submitted_connect);

                    for _ in 0..16 {
                        let mut c_fut = Box::pin(udp.connect(recv_addr));
                        assert!(poll_once(&mut c_fut).await.is_none());
                        Timer::new(Duration::from_millis(1)).await;
                        drop(c_fut);
                    }

                    for _ in 0..32 {
                        let mut c_fut = Box::pin(udp.connect(recv_addr));
                        assert!(poll_once(&mut c_fut).await.is_none());
                        udp.socket.tx_yolo.set(false);
                        let mut s_fut = Box::pin(udp.send_to(b"ring-drop-interleaved", recv_addr));
                        let _ = poll_once(&mut s_fut).await;
                        drop(c_fut);
                        drop(s_fut);
                    }

                    let deadline = Instant::now() + Duration::from_secs(3);
                    while count_open_fds() != baseline_fds && Instant::now() < deadline {
                        Timer::new(Duration::from_millis(10)).await;
                    }
                    assert_eq!(
                        count_open_fds(),
                        baseline_fds,
                        "FD leak after 64 connect/send_to cancellations"
                    );
                    assert_eq!(udp.as_raw_fd(), orig_fd);
                    assert!(udp.local_addr().is_ok());

                    udp.socket.tx_yolo.set(false);
                    assert_eq!(udp.send_to(b"still-alive", recv_addr).await.unwrap(), 11);
                    receiver
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut saw_alive = false;
                    let drain_dl = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < drain_dl {
                        let (n, _) = receiver.recv_from(&mut buf).await.unwrap();
                        if &buf[..n] == b"still-alive" {
                            saw_alive = true;
                            break;
                        }
                    }
                    assert!(saw_alive, "socket stopped sending after cancellation storm");

                    dns_task.cancel().await;
                });
        }

        /// Regression: with `RLIMIT_NOFILE` tightened to leave exactly 1 spare
        /// FD above baseline, sync multi-address `TcpListenerBuilder::bind`
        /// and `UdpSocket::bind` over 8 occupied loopback addresses + 1 free
        /// address both succeed (proving per-iteration FD close), and with 0
        /// spare FDs both return raw `EMFILE`.
        #[test]
        fn sync_multi_address_bind_one_spare_fd_and_emfile() {
            test_executor!(async move {
                let tcp_holders: Vec<std::net::TcpListener> = (0..8)
                    .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
                    .collect();
                let mut tcp_addrs: Vec<SocketAddr> = tcp_holders
                    .iter()
                    .map(|l| l.local_addr().unwrap())
                    .collect();
                tcp_addrs.push("127.0.0.1:0".parse().unwrap());

                let udp_holders: Vec<std::net::UdpSocket> = (0..8)
                    .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
                    .collect();
                let mut udp_addrs: Vec<SocketAddr> = udp_holders
                    .iter()
                    .map(|u| u.local_addr().unwrap())
                    .collect();
                udp_addrs.push("127.0.0.1:0".parse().unwrap());

                set_exact_spare_fds(1);

                let bound_tcp = TcpListenerBuilder::new()
                    .reuse_port(false)
                    .bind(tcp_addrs.as_slice())
                    .expect("TcpListenerBuilder::bind should succeed with 1 spare FD");
                assert!(!tcp_holders
                    .iter()
                    .any(|h| h.local_addr().unwrap() == bound_tcp.local_addr().unwrap()));
                drop(bound_tcp);

                let bound_udp = UdpSocket::bind(udp_addrs.as_slice())
                    .expect("UdpSocket::bind should succeed with 1 spare FD");
                assert!(!udp_holders
                    .iter()
                    .any(|h| h.local_addr().unwrap() == bound_udp.local_addr().unwrap()));
                drop(bound_udp);

                set_exact_spare_fds(0);

                assert_raw_os_err(
                    TcpListenerBuilder::new().bind(tcp_addrs.as_slice()),
                    libc::EMFILE,
                );
                assert_raw_os_err(UdpSocket::bind(udp_addrs.as_slice()), libc::EMFILE);
            });
        }
    }
}
