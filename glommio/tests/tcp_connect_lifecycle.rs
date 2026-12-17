//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! External integration tests exercising the full TCP connect lifecycle from
//! outside the crate: IPv4/IPv6/scoped-IPv6 literal fast paths, multi-address
//! RFC 8305 Happy Eyeballs failover, native shard-local async Hickory DNS
//! resolution (UDP, TCP fallback, parallel A+AAAA, caching, nameserver
//! failover, spoofed TXID rejection, search domains), mid-flight DNS and
//! connect cancellation FD-leak + zero-OS-thread verification, native
//! `TcpKeepalive` verified via both glommio APIs and raw `libc::getsockopt`,
//! and `TcpConnector` options (`IP_TTL`, `IPV6_UNICAST_HOPS`, bounds checks)
//! and `ErrorKind` preservation.

use futures_lite::{
    future::{poll_once, try_zip, yield_now},
    io::{AsyncReadExt, AsyncWriteExt},
};
use glommio::{
    net::{
        lookup_host, DnsConfig, DnsError, Preallocated, TcpConnector, TcpKeepalive, TcpListener,
        TcpListenerBuilder, TcpStream, ToSocketAddrs, UdpSocket, UnixListener, UnixStream,
    },
    timer::Timer,
    GlommioError, Latency, LocalExecutor, LocalExecutorBuilder, LocalExecutorPoolBuilder,
    Placement, PoolPlacement, Shares,
};
use hickory_proto::{
    op::{Message, OpCode, ResponseCode},
    rr::{
        rdata::{A, AAAA, SOA},
        Name, RData, Record, RecordType,
    },
};
use rusty_fork::rusty_fork_test;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::{
    cell::Cell,
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd},
    path::PathBuf,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// Unique counter for temporary test directory names within a process.
static TMP_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Local loopback TCP blackhole backed by a `listen(0)` socket whose accept
/// queue is saturated with unaccepted filler connections so subsequent TCP
/// connects genuinely hang in `SYN_SENT` on loopback with zero off-machine
/// traffic.
struct LoopbackBlackhole {
    _listener: Socket,
    _fillers: Vec<Socket>,
    addr: SocketAddr,
}

impl LoopbackBlackhole {
    fn new() -> Self {
        Self::bind_ip_port(Ipv4Addr::LOCALHOST, 0).expect("failed to create loopback blackhole")
    }

    fn bind_ip_port(ip: Ipv4Addr, port: u16) -> io::Result<Self> {
        let listener = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        let bind_addr = SocketAddr::from((ip, port));
        listener.bind(&SockAddr::from(bind_addr))?;
        listener.listen(0)?;
        let addr = listener.local_addr()?.as_socket().unwrap();
        let sock_addr = SockAddr::from(addr);
        let mut fillers = Vec::new();
        let mut saturated = false;
        for _ in 0..32 {
            let client = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
            client.set_nonblocking(true)?;
            let stayed_pending = match client.connect(&sock_addr) {
                Ok(()) => false,
                Err(err)
                    if err.kind() == ErrorKind::WouldBlock
                        || err.raw_os_error() == Some(libc::EINPROGRESS) =>
                {
                    let mut pfd = libc::pollfd {
                        fd: client.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let ready = loop {
                        let ret = unsafe { libc::poll(&mut pfd, 1, 15) };
                        if ret < 0 && io::Error::last_os_error().kind() == ErrorKind::Interrupted {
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
            _listener: listener,
            _fillers: fillers,
            addr,
        })
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn ip(&self) -> Ipv4Addr {
        match self.addr {
            SocketAddr::V4(v4) => *v4.ip(),
            SocketAddr::V6(_) => unreachable!("LoopbackBlackhole binds IPv4"),
        }
    }
}

/// Binds a live `TcpListener` on `127.0.0.1:0` alongside `blackhole_count`
/// `LoopbackBlackhole` listeners on distinct `127.0.0.x` loopback IPs sharing
/// the listener's port, retrying on `EADDRINUSE` so parallel tests never
/// collide.
fn bind_live_with_blackholes(blackhole_count: usize) -> (TcpListener, Vec<LoopbackBlackhole>) {
    assert!(blackhole_count <= 200);
    for _ in 0..32 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut blackholes = Vec::with_capacity(blackhole_count);
        let mut conflict = false;
        for i in 0..blackhole_count {
            let ip = Ipv4Addr::new(127, 0, 0, (2 + i) as u8);
            match LoopbackBlackhole::bind_ip_port(ip, port) {
                Ok(bh) => blackholes.push(bh),
                Err(err) if err.kind() == ErrorKind::AddrInUse => {
                    conflict = true;
                    break;
                }
                Err(err) => panic!("failed to bind loopback blackhole {ip}:{port}: {err}"),
            }
        }
        if !conflict {
            return (listener, blackholes);
        }
    }
    panic!("failed to reserve shared ephemeral port for loopback blackholes");
}

/// RAII temporary directory removed automatically on drop.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Creates a fresh empty directory under `std::env::temp_dir()`.
    fn new(prefix: &str) -> Self {
        let id = TMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "glommio-tcp-connect-lifecycle-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("failed to create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Asserts that `res` is `Err(GlommioError::IoError(err))` with `expected`
/// `ErrorKind`, returning the underlying `io::Error` for further checks.
fn assert_io_err<T>(res: glommio::Result<T>, expected: ErrorKind) -> io::Error {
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

/// Reserves an ephemeral IPv4 loopback port on a bound, non-listening socket so
/// connects immediately fail with `ECONNREFUSED` without a TOCTOU port-reuse
/// race while the returned `Socket` guard remains alive.
fn closed_loopback_v4() -> (Socket, SocketAddr) {
    let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
    let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    sock.bind(&SockAddr::from(bind_addr)).unwrap();
    let addr = sock.local_addr().unwrap().as_socket().unwrap();
    (sock, addr)
}

/// Verifies bidirectional data transfer on a connected client/server pair.
async fn echo_round_trip(client: &mut TcpStream, server: &mut TcpStream) {
    client.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    server.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping");

    server.write_all(b"pong").await.unwrap();
    let mut reply = [0u8; 4];
    client.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"pong");
}

/// Reads an integer socket option directly through `libc::getsockopt`.
fn raw_getsockopt_int(fd: RawFd, level: libc::c_int, name: libc::c_int) -> libc::c_int {
    let mut val: libc::c_int = -1;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let ret = unsafe {
        libc::getsockopt(
            fd,
            level,
            name,
            (&mut val as *mut libc::c_int).cast::<libc::c_void>(),
            &mut len,
        )
    };
    assert_eq!(
        ret,
        0,
        "getsockopt({level}, {name}) failed: {}",
        io::Error::last_os_error()
    );
    assert_eq!(len as usize, std::mem::size_of::<libc::c_int>());
    val
}

/// Reads `(SO_KEEPALIVE, TCP_KEEPIDLE, TCP_KEEPINTVL, TCP_KEEPCNT)` directly
/// from the kernel via `libc::getsockopt`.
fn raw_keepalive(fd: RawFd) -> (libc::c_int, libc::c_int, libc::c_int, libc::c_int) {
    (
        raw_getsockopt_int(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE),
        raw_getsockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_KEEPIDLE),
        raw_getsockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL),
        raw_getsockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT),
    )
}

/// Asserts that both glommio's `.keepalive()` result and raw `libc::getsockopt`
/// agree on the expected enabled state and probe parameters.
fn assert_keepalive_exact(
    fd: RawFd,
    api: Option<TcpKeepalive>,
    expected: Option<(libc::c_int, libc::c_int, libc::c_int)>,
) {
    let (enabled, idle, intvl, cnt) = raw_keepalive(fd);
    match expected {
        Some((exp_idle, exp_intvl, exp_cnt)) => {
            let exp_ka = TcpKeepalive::new()
                .with_time(Duration::from_secs(exp_idle as u64))
                .with_interval(Duration::from_secs(exp_intvl as u64))
                .with_retries(exp_cnt as u32);
            assert_eq!(api, Some(exp_ka));
            assert_eq!(enabled, 1, "expected SO_KEEPALIVE == 1");
            assert_eq!(idle, exp_idle, "expected TCP_KEEPIDLE == {exp_idle}");
            assert_eq!(intvl, exp_intvl, "expected TCP_KEEPINTVL == {exp_intvl}");
            assert_eq!(cnt, exp_cnt, "expected TCP_KEEPCNT == {exp_cnt}");
        }
        None => {
            assert_eq!(api, None);
            assert_eq!(enabled, 0, "expected SO_KEEPALIVE == 0");
        }
    }
}

/// Counts open file descriptors for the current process via `/proc/self/fd`.
fn count_open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .expect("failed to read /proc/self/fd")
        .count()
}

/// Counts OS threads belonging to the current process via `/proc/self/task`.
fn count_os_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("failed to read /proc/self/task")
        .count()
}

/// Reserves a matching UDP socket and TCP listener on the same ephemeral
/// IPv4 loopback port so a local mock DNS server can serve both UDP queries
/// and TC-bit TCP fallback without a TOCTOU port-reuse race.
fn bind_mock_dns_udp_and_tcp() -> (std::net::UdpSocket, std::net::TcpListener, SocketAddr) {
    for _ in 0..32 {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = udp.local_addr().unwrap();
        if let Ok(tcp) = std::net::TcpListener::bind(addr) {
            return (udp, tcp, addr);
        }
    }
    panic!("failed to reserve a shared UDP+TCP ephemeral loopback port");
}

/// Converts a pre-bound `std::net::TcpListener` into a Glommio `TcpListener`.
///
/// # Safety
///
/// Transfers unique ownership of the open listening socket descriptor from
/// `std_tcp` directly into [`TcpListener::from_raw_fd`].
fn glommio_tcp_listener(std_tcp: std::net::TcpListener) -> TcpListener {
    unsafe { TcpListener::from_raw_fd(std_tcp.into_raw_fd()) }
}

/// Returns a `Placement` pinned to the first allowed CPU in the current
/// process affinity mask, falling back to `Placement::Unbound` if unavailable.
fn pinned_placement() -> Placement {
    let Ok(mask) = nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(0)) else {
        return Placement::Unbound;
    };
    for cpu in 0..nix::sched::CpuSet::count() {
        if mask.is_set(cpu).unwrap_or(false) {
            return Placement::Fixed(cpu);
        }
    }
    Placement::Unbound
}

/// Verifies IPv4 and IPv6 literal and typed-address fast paths across
/// `lookup_host`, `TcpStream::connect`, `TcpStream::connect_timeout`, and
/// `TcpConnector::connect`.
#[test]
fn ipv4_and_ipv6_literal_fast_path() {
    LocalExecutor::default().run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let v4_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let addr_string = format!("127.0.0.1:{port}");
        let host_string = String::from("127.0.0.1");
        let addr_slice: &[SocketAddr] = &[addr];

        assert_eq!(
            poll_once(Box::pin(lookup_host(addr_string.as_str())))
                .await
                .expect("IPv4 literal must resolve on first poll")
                .unwrap()
                .collect::<Vec<_>>(),
            vec![addr]
        );
        assert_eq!(
            poll_once(Box::pin(lookup_host("[::1]:8080")))
                .await
                .expect("IPv6 literal must resolve on first poll")
                .unwrap()
                .collect::<Vec<_>>(),
            vec![SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::LOCALHOST,
                8080,
                0,
                0
            ))]
        );
        let lo_scope = unsafe { libc::if_nametoindex(c"lo".as_ptr()) };
        assert!(lo_scope > 0);
        let expected_scoped = SocketAddr::V6(SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            8080,
            0,
            lo_scope,
        ));
        assert_eq!(
            poll_once(Box::pin(lookup_host("[fe80::1%lo]:8080")))
                .await
                .expect("scoped IPv6 literal must resolve on first poll")
                .unwrap()
                .collect::<Vec<_>>(),
            vec![expected_scoped]
        );
        assert_eq!(
            lookup_host(("fe80::1%lo", 8080))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![expected_scoped]
        );
        assert_io_err(
            lookup_host("[fe80::1%nonexistent_iface_xyz]:8080").await,
            ErrorKind::InvalidInput,
        );

        assert_eq!(
            lookup_host(addr_string.as_str())
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![addr]
        );
        assert_eq!(
            lookup_host(addr).await.unwrap().collect::<Vec<_>>(),
            vec![addr]
        );
        assert_eq!(
            lookup_host(v4_addr).await.unwrap().collect::<Vec<_>>(),
            vec![addr]
        );
        assert_eq!(
            lookup_host((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![addr]
        );
        assert_eq!(
            lookup_host((IpAddr::V4(Ipv4Addr::LOCALHOST), port))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![addr]
        );
        assert_eq!(
            lookup_host(addr_string.clone())
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![addr]
        );
        assert_eq!(
            lookup_host((&host_string, port))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![addr]
        );
        assert_eq!(
            lookup_host((host_string.clone(), port))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![addr]
        );
        assert_eq!(
            lookup_host(("127.0.0.1", port))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![addr]
        );
        assert_eq!(
            lookup_host(addr_slice).await.unwrap().collect::<Vec<_>>(),
            vec![addr]
        );

        assert_io_err(lookup_host("no-port-here").await, ErrorKind::InvalidInput);
        assert_io_err(lookup_host("127.0.0.1:abc").await, ErrorKind::InvalidInput);
        assert_io_err(lookup_host("::1").await, ErrorKind::InvalidInput);
        assert_io_err(
            lookup_host(("bad\0host", 80)).await,
            ErrorKind::InvalidInput,
        );

        let verify_v4 = |res: glommio::Result<TcpStream>| async {
            let mut client = res.unwrap();
            let mut server = listener.accept().await.unwrap();
            assert_eq!(client.peer_addr().unwrap(), addr);
            echo_round_trip(&mut client, &mut server).await;
        };

        let timeout = Duration::from_secs(5);
        let connector = TcpConnector::new();

        verify_v4(TcpStream::connect(addr_string.as_str()).await).await;
        verify_v4(TcpStream::connect(addr).await).await;
        verify_v4(TcpStream::connect(v4_addr).await).await;
        verify_v4(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await).await;
        verify_v4(TcpStream::connect((IpAddr::V4(Ipv4Addr::LOCALHOST), port)).await).await;
        verify_v4(TcpStream::connect(addr_string.clone()).await).await;
        verify_v4(TcpStream::connect((&host_string, port)).await).await;
        verify_v4(TcpStream::connect(addr_slice).await).await;

        verify_v4(TcpStream::connect_timeout(addr_string.as_str(), timeout).await).await;
        verify_v4(TcpStream::connect_timeout(addr, timeout).await).await;
        verify_v4(TcpStream::connect_timeout(v4_addr, timeout).await).await;
        verify_v4(TcpStream::connect_timeout((Ipv4Addr::LOCALHOST, port), timeout).await).await;
        verify_v4(
            TcpStream::connect_timeout((IpAddr::V4(Ipv4Addr::LOCALHOST), port), timeout).await,
        )
        .await;
        verify_v4(TcpStream::connect_timeout(addr_string.clone(), timeout).await).await;
        verify_v4(TcpStream::connect_timeout((&host_string, port), timeout).await).await;
        verify_v4(TcpStream::connect_timeout(addr_slice, timeout).await).await;

        verify_v4(connector.connect(addr_string.as_str()).await).await;
        verify_v4(connector.connect(addr).await).await;
        verify_v4(connector.connect(v4_addr).await).await;
        verify_v4(connector.connect((Ipv4Addr::LOCALHOST, port)).await).await;
        verify_v4(
            connector
                .connect((IpAddr::V4(Ipv4Addr::LOCALHOST), port))
                .await,
        )
        .await;
        verify_v4(connector.connect(addr_string.clone()).await).await;
        verify_v4(connector.connect((&host_string, port)).await).await;
        verify_v4(connector.connect(addr_slice).await).await;

        let probe_v6 = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 8080, 0, 0));
        let probe_v6_host = String::from("::1");
        assert_eq!(
            lookup_host("[::1]:8080").await.unwrap().collect::<Vec<_>>(),
            vec![probe_v6]
        );
        assert_eq!(
            lookup_host(("::1", 8080))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![probe_v6]
        );
        assert_eq!(
            lookup_host(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 8080, 0, 0))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![probe_v6]
        );
        assert_eq!(
            lookup_host((Ipv6Addr::LOCALHOST, 8080))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![probe_v6]
        );
        assert_eq!(
            lookup_host((&probe_v6_host, 8080))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![probe_v6]
        );

        let v6_listener = match TcpListener::bind("[::1]:0") {
            Ok(l) => l,
            Err(GlommioError::IoError(ref err))
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EADDRNOTAVAIL) | Some(libc::EAFNOSUPPORT)
                ) =>
            {
                return;
            }
            Err(err) => panic!("unexpected error binding IPv6 loopback: {err}"),
        };
        let v6_addr = v6_listener.local_addr().unwrap();
        let v6_port = v6_addr.port();
        let v6_str = format!("[::1]:{v6_port}");
        let v6_host = String::from("::1");
        let v6_slice: &[SocketAddr] = &[v6_addr];

        assert_eq!(
            lookup_host(v6_str.as_str())
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![v6_addr]
        );
        assert_eq!(
            lookup_host(("::1", v6_port))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            vec![v6_addr]
        );

        let verify_v6 = |res: glommio::Result<TcpStream>| async {
            let mut client = res.unwrap();
            let mut server = v6_listener.accept().await.unwrap();
            assert_eq!(client.peer_addr().unwrap(), v6_addr);
            echo_round_trip(&mut client, &mut server).await;
        };

        verify_v6(TcpStream::connect(v6_str.as_str()).await).await;
        verify_v6(TcpStream::connect(("::1", v6_port)).await).await;
        verify_v6(TcpStream::connect((&v6_host, v6_port)).await).await;
        verify_v6(TcpStream::connect(v6_slice).await).await;

        verify_v6(TcpStream::connect_timeout(v6_str.as_str(), timeout).await).await;
        verify_v6(TcpStream::connect_timeout(("::1", v6_port), timeout).await).await;

        verify_v6(connector.connect(v6_str.as_str()).await).await;
        verify_v6(connector.connect(("::1", v6_port)).await).await;
    });
}

/// Verifies multi-address failover from a closed port to a healthy listener
/// without waiting for the 250ms Happy Eyeballs stagger, failover past a
/// blackholed first address, last-error preservation when all addresses fail,
/// and `InvalidInput` on an empty address slice.
#[test]
fn multi_address_failover_and_error_preservation() {
    LocalExecutor::default().run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = listener.local_addr().unwrap();
        let (_closed_guard, closed_addr) = closed_loopback_v4();
        let addrs: &[SocketAddr] = &[closed_addr, live_addr];

        let start = Instant::now();
        let (mut server, mut client) = try_zip(listener.accept(), TcpStream::connect(addrs))
            .await
            .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(client.peer_addr().unwrap(), live_addr);
        assert!(
            elapsed < Duration::from_millis(200),
            "TcpStream::connect failover took {elapsed:?}"
        );
        echo_round_trip(&mut client, &mut server).await;
        drop((client, server));

        let start = Instant::now();
        let (mut server, mut client) = try_zip(
            listener.accept(),
            TcpStream::connect_timeout(addrs, Duration::from_secs(5)),
        )
        .await
        .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(client.peer_addr().unwrap(), live_addr);
        assert!(
            elapsed < Duration::from_millis(200),
            "TcpStream::connect_timeout failover took {elapsed:?}"
        );
        echo_round_trip(&mut client, &mut server).await;
        drop((client, server));

        let connector = TcpConnector::new()
            .timeout(Some(Duration::from_secs(5)))
            .nodelay(true);
        let start = Instant::now();
        let (mut server, mut client) = try_zip(listener.accept(), connector.connect(addrs))
            .await
            .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(client.peer_addr().unwrap(), live_addr);
        assert!(client.nodelay().unwrap());
        assert!(
            elapsed < Duration::from_millis(200),
            "TcpConnector::connect failover took {elapsed:?}"
        );
        echo_round_trip(&mut client, &mut server).await;
        drop((client, server));

        let bh = LoopbackBlackhole::new();
        let blackholed = bh.addr();
        let (mut server, mut client) = try_zip(
            listener.accept(),
            TcpStream::connect_timeout(&[blackholed, live_addr][..], Duration::from_secs(2)),
        )
        .await
        .unwrap();
        assert_eq!(client.peer_addr().unwrap(), live_addr);
        echo_round_trip(&mut client, &mut server).await;
        drop((client, server, bh));

        let (_closed_guard_1, closed_1) = closed_loopback_v4();
        let (_closed_guard_2, closed_2) = closed_loopback_v4();
        let all_closed: &[SocketAddr] = &[closed_1, closed_2];

        let start = Instant::now();
        assert_io_err(
            TcpStream::connect(all_closed).await,
            ErrorKind::ConnectionRefused,
        );
        assert!(start.elapsed() < Duration::from_secs(1));

        let start = Instant::now();
        assert_io_err(
            TcpStream::connect_timeout(all_closed, Duration::from_secs(5)).await,
            ErrorKind::ConnectionRefused,
        );
        assert!(start.elapsed() < Duration::from_secs(1));

        assert_io_err(
            connector.connect(all_closed).await,
            ErrorKind::ConnectionRefused,
        );

        let empty: &[SocketAddr] = &[];
        assert_io_err(TcpStream::connect(empty).await, ErrorKind::InvalidInput);
        assert_io_err(
            TcpStream::connect_timeout(empty, Duration::from_secs(1)).await,
            ErrorKind::InvalidInput,
        );
        assert_io_err(connector.connect(empty).await, ErrorKind::InvalidInput);
    });
}

/// Verifies real asynchronous network hostname resolution via `lookup_host`
/// and `TcpStream::connect` against a delayed local mock UDP DNS server (using
/// `DnsConfig::custom` with `use_hosts_file(false)` and a non-localhost name,
/// never touching host `/etc/resolv.conf` or `/etc/hosts`) while a sibling
/// `Timer` task keeps ticking on the same pinned executor core.
#[test]
fn non_blocking_dns_resolution_with_sibling_timer() {
    let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mock_addr = mock_udp.local_addr().unwrap();

    let ex = LocalExecutorBuilder::new(pinned_placement())
        .dns_config(
            DnsConfig::custom([mock_addr])
                .timeout(Duration::from_secs(2))
                .attempts(1)
                .use_hosts_file(false)
                .cache_capacity(0),
        )
        .make()
        .unwrap();
    ex.run(async move {
        let udp = Rc::new(UdpSocket::from(Socket::from(mock_udp)));
        let dns_queries = Rc::new(Cell::new(0usize));
        let dns_task = glommio::spawn_local({
            let udp = Rc::clone(&udp);
            let dns_queries = Rc::clone(&dns_queries);
            async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    dns_queries.set(dns_queries.get() + 1);
                    let udp_reply = Rc::clone(&udp);
                    glommio::spawn_local(async move {
                        Timer::new(Duration::from_millis(12)).await;
                        let q = req.queries[0].clone();
                        let qname = q.name.to_ascii().to_ascii_lowercase();
                        let mut resp = Message::response(req.metadata.id, OpCode::Query);
                        resp.add_query(q.clone());
                        if qname == "service.nonblocking.test." && q.query_type == RecordType::A {
                            resp.add_answer(Record::from_rdata(
                                q.name,
                                60,
                                RData::A(A(Ipv4Addr::LOCALHOST)),
                            ));
                        }
                        let _ = udp_reply.send_to(&resp.to_vec().unwrap(), peer).await;
                    })
                    .detach();
                }
            }
        });

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = listener.local_addr().unwrap();
        let port = live_addr.port();

        let ticks = Rc::new(Cell::new(0usize));
        let stop = Rc::new(Cell::new(false));
        let ticker = glommio::spawn_local({
            let ticks = Rc::clone(&ticks);
            let stop = Rc::clone(&stop);
            async move {
                while !stop.get() {
                    Timer::new(Duration::from_millis(1)).await;
                    ticks.set(ticks.get() + 1);
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut attempts = 0usize;
        while ticks.get() < 5 || attempts < 4 {
            assert!(
                Instant::now() < deadline,
                "sibling timer stalled at {} ticks after {attempts} DNS connects",
                ticks.get()
            );
            let resolved: Vec<SocketAddr> = lookup_host(("service.nonblocking.test", port))
                .await
                .unwrap()
                .collect();
            assert_eq!(resolved, vec![live_addr]);

            let (mut server, mut client) = try_zip(
                listener.accept(),
                TcpStream::connect(("service.nonblocking.test", port)),
            )
            .await
            .unwrap();
            assert_eq!(client.peer_addr().unwrap(), live_addr);
            echo_round_trip(&mut client, &mut server).await;
            attempts += 1;
        }

        let str_resolved: Vec<SocketAddr> = lookup_host(format!("service.nonblocking.test:{port}"))
            .await
            .unwrap()
            .collect();
        assert_eq!(str_resolved, vec![live_addr]);

        let (mut server, mut client) = try_zip(
            listener.accept(),
            TcpStream::connect_timeout(
                format!("service.nonblocking.test:{port}"),
                Duration::from_secs(5),
            ),
        )
        .await
        .unwrap();
        echo_round_trip(&mut client, &mut server).await;

        stop.set(true);
        ticker.await;
        dns_task.cancel().await;
        assert!(
            ticks.get() >= 5,
            "expected sibling timer ticks >= 5, got {}",
            ticks.get()
        );
        assert!(
            dns_queries.get() >= 10,
            "expected real mock UDP DNS queries >= 10, got {}",
            dns_queries.get()
        );
    });
}

/// Verifies `TcpKeepalive` across `TcpStream`, `TcpWriteHalf`, `TcpListener`,
/// `TcpListenerBuilder::keepalive`, and `TcpConnector::keepalive` using both
/// glommio's `.keepalive()` API and direct `libc::getsockopt` inspection, plus
/// full invalid-parameter rejection without socket state mutation.
#[test]
fn tcp_keepalive_verified_via_api_and_raw_getsockopt() {
    let ka = TcpKeepalive::new()
        .with_time(Duration::from_secs(45))
        .with_interval(Duration::from_secs(10))
        .with_retries(5);
    assert_eq!(ka.time(), Some(Duration::from_secs(45)));
    assert_eq!(ka.interval(), Some(Duration::from_secs(10)));
    assert_eq!(ka.retries(), Some(5));
    assert_eq!(TcpKeepalive::default(), TcpKeepalive::new());
    let ka_copy = ka;
    assert_eq!(ka, ka_copy);
    let mut h1 = DefaultHasher::new();
    let mut h2 = DefaultHasher::new();
    ka.hash(&mut h1);
    ka_copy.hash(&mut h2);
    assert_eq!(h1.finish(), h2.finish());
    assert!(format!("{ka:?}").contains("TcpKeepalive"));

    let invalid_cases = [
        TcpKeepalive::new().with_time(Duration::ZERO),
        TcpKeepalive::new().with_time(Duration::from_millis(500)),
        TcpKeepalive::new().with_time(Duration::from_secs(32_768)),
        TcpKeepalive::new().with_interval(Duration::ZERO),
        TcpKeepalive::new().with_interval(Duration::from_millis(500)),
        TcpKeepalive::new().with_interval(Duration::from_secs(32_768)),
        TcpKeepalive::new().with_retries(0),
        TcpKeepalive::new().with_retries(128),
        TcpKeepalive::new()
            .with_time(Duration::from_secs(30))
            .with_interval(Duration::from_secs(8))
            .with_retries(128),
    ];

    LocalExecutor::default().run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let (_server, stream) = try_zip(listener.accept(), TcpStream::connect(addr))
            .await
            .unwrap();
        let stream_fd = stream.as_raw_fd();

        assert_keepalive_exact(stream_fd, stream.keepalive().unwrap(), None);
        let default_raw = raw_keepalive(stream_fd);
        assert_eq!(default_raw.0, 0);

        for bad in invalid_cases {
            assert_io_err(stream.set_keepalive(Some(bad)), ErrorKind::InvalidInput);
            assert_eq!(
                stream.keepalive().unwrap(),
                None,
                "invalid {bad:?} enabled SO_KEEPALIVE"
            );
            assert_eq!(
                raw_keepalive(stream_fd),
                default_raw,
                "invalid {bad:?} mutated socket keepalive state"
            );
        }

        stream.set_keepalive(Some(TcpKeepalive::new())).unwrap();
        let os_default = stream.keepalive().unwrap().expect("SO_KEEPALIVE enabled");
        let (enabled, idle, intvl, cnt) = raw_keepalive(stream_fd);
        assert_eq!(enabled, 1);
        assert!(idle >= 1 && intvl >= 1 && cnt >= 1);
        assert_eq!(os_default.time(), Some(Duration::from_secs(idle as u64)));
        assert_eq!(
            os_default.interval(),
            Some(Duration::from_secs(intvl as u64))
        );
        assert_eq!(os_default.retries(), Some(cnt as u32));

        stream.set_keepalive(Some(ka)).unwrap();
        assert_keepalive_exact(stream_fd, stream.keepalive().unwrap(), Some((45, 10, 5)));

        for bad in invalid_cases {
            assert_io_err(stream.set_keepalive(Some(bad)), ErrorKind::InvalidInput);
            assert_keepalive_exact(stream_fd, stream.keepalive().unwrap(), Some((45, 10, 5)));
        }

        stream.set_keepalive(None).unwrap();
        assert_keepalive_exact(stream_fd, stream.keepalive().unwrap(), None);

        let (_rx, tx) = stream.split();
        let tx_fd = tx.as_raw_fd();
        assert_keepalive_exact(tx_fd, tx.keepalive().unwrap(), None);
        tx.set_keepalive(Some(ka)).unwrap();
        assert_keepalive_exact(tx_fd, tx.keepalive().unwrap(), Some((45, 10, 5)));
        tx.set_keepalive(None).unwrap();
        assert_keepalive_exact(tx_fd, tx.keepalive().unwrap(), None);

        listener.set_keepalive(Some(ka)).unwrap();
        assert_keepalive_exact(
            listener.as_raw_fd(),
            listener.keepalive().unwrap(),
            Some((45, 10, 5)),
        );
        let (accepted, _client) = try_zip(listener.accept(), TcpStream::connect(addr))
            .await
            .unwrap();
        assert_keepalive_exact(
            accepted.as_raw_fd(),
            accepted.keepalive().unwrap(),
            Some((45, 10, 5)),
        );

        listener.set_keepalive(None).unwrap();
        assert_keepalive_exact(listener.as_raw_fd(), listener.keepalive().unwrap(), None);
        let (accepted_off, _client) = try_zip(listener.accept(), TcpStream::connect(addr))
            .await
            .unwrap();
        assert_keepalive_exact(
            accepted_off.as_raw_fd(),
            accepted_off.keepalive().unwrap(),
            None,
        );

        let built_listener = TcpListenerBuilder::new()
            .keepalive(Some(ka))
            .bind("127.0.0.1:0")
            .unwrap();
        assert_keepalive_exact(
            built_listener.as_raw_fd(),
            built_listener.keepalive().unwrap(),
            Some((45, 10, 5)),
        );
        let built_addr = built_listener.local_addr().unwrap();
        let (built_accepted, _client) =
            try_zip(built_listener.accept(), TcpStream::connect(built_addr))
                .await
                .unwrap();
        assert_keepalive_exact(
            built_accepted.as_raw_fd(),
            built_accepted.keepalive().unwrap(),
            Some((45, 10, 5)),
        );

        let connector = TcpConnector::new().keepalive(Some(ka));
        let (_server, conn_stream) = try_zip(listener.accept(), connector.connect(addr))
            .await
            .unwrap();
        assert_keepalive_exact(
            conn_stream.as_raw_fd(),
            conn_stream.keepalive().unwrap(),
            Some((45, 10, 5)),
        );

        let (_server_buf, raw_buf_stream) = try_zip(listener.accept(), TcpStream::connect(addr))
            .await
            .unwrap();
        let buffered_stream: TcpStream<Preallocated> = raw_buf_stream.buffered();
        assert_keepalive_exact(
            buffered_stream.as_raw_fd(),
            buffered_stream.keepalive().unwrap(),
            None,
        );
        let trunc_ka = TcpKeepalive::new()
            .with_time(Duration::from_millis(2500))
            .with_interval(Duration::from_millis(1900))
            .with_retries(3);
        buffered_stream.set_keepalive(Some(trunc_ka)).unwrap();
        assert_keepalive_exact(
            buffered_stream.as_raw_fd(),
            buffered_stream.keepalive().unwrap(),
            Some((2, 1, 3)),
        );
        buffered_stream.set_keepalive(None).unwrap();
        assert_keepalive_exact(
            buffered_stream.as_raw_fd(),
            buffered_stream.keepalive().unwrap(),
            None,
        );

        for bad in invalid_cases {
            assert_io_err(
                TcpListenerBuilder::new()
                    .keepalive(Some(bad))
                    .bind("127.0.0.1:0"),
                ErrorKind::InvalidInput,
            );
            assert_io_err(
                TcpConnector::new().keepalive(Some(bad)).connect(addr).await,
                ErrorKind::InvalidInput,
            );
        }
    });
}

/// Verifies `TcpConnector` pre-connect options (`nodelay`, `ttl`, `keepalive`,
/// `timeout`), zero-duration `InvalidInput` rejection, and `TimedOut` /
/// `ETIMEDOUT` preservation across single-address and Happy Eyeballs paths.
#[test]
fn tcp_connector_options_and_error_kind_preservation() {
    LocalExecutor::default().run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let ka = TcpKeepalive::new()
            .with_time(Duration::from_secs(45))
            .with_interval(Duration::from_secs(10))
            .with_retries(5);

        let connector = TcpConnector::new()
            .nodelay(true)
            .ttl(42)
            .keepalive(Some(ka))
            .timeout(Some(Duration::from_secs(5)));

        for _ in 0..2 {
            let (mut server, mut client) = try_zip(listener.accept(), connector.connect(addr))
                .await
                .unwrap();
            assert!(client.nodelay().unwrap());
            assert_ne!(
                raw_getsockopt_int(client.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_NODELAY),
                0
            );
            assert_eq!(client.ttl().unwrap(), 42);
            assert_eq!(
                raw_getsockopt_int(client.as_raw_fd(), libc::IPPROTO_IP, libc::IP_TTL),
                42
            );
            assert_keepalive_exact(
                client.as_raw_fd(),
                client.keepalive().unwrap(),
                Some((45, 10, 5)),
            );
            echo_round_trip(&mut client, &mut server).await;
        }

        match TcpListener::bind("[::1]:0") {
            Ok(v6_listener) => {
                let v6_addr = v6_listener.local_addr().unwrap();
                let (mut v6_server, mut v6_client) = try_zip(
                    v6_listener.accept(),
                    TcpConnector::new().ttl(55).nodelay(true).connect(v6_addr),
                )
                .await
                .unwrap();
                assert_eq!(
                    raw_getsockopt_int(
                        v6_client.as_raw_fd(),
                        libc::IPPROTO_IPV6,
                        libc::IPV6_UNICAST_HOPS,
                    ),
                    55
                );
                echo_round_trip(&mut v6_client, &mut v6_server).await;
            }
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EADDRNOTAVAIL | libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT)
                ) => {}
            Err(err) => panic!("unexpected IPv6 loopback bind error: {err:?}"),
        }

        for bad_ttl in [0, 256, u32::MAX] {
            assert_io_err(
                TcpConnector::new().ttl(bad_ttl).connect(addr).await,
                ErrorKind::InvalidInput,
            );
        }

        let no_nagle_off = TcpConnector::new().nodelay(false);
        let (_server, client) = try_zip(listener.accept(), no_nagle_off.connect(addr))
            .await
            .unwrap();
        assert!(!client.nodelay().unwrap());

        assert_io_err(
            TcpConnector::new()
                .timeout(Some(Duration::ZERO))
                .connect(addr)
                .await,
            ErrorKind::InvalidInput,
        );
        assert_io_err(
            TcpStream::connect_timeout(addr, Duration::ZERO).await,
            ErrorKind::InvalidInput,
        );

        let bh_a = LoopbackBlackhole::new();
        let bh_b = LoopbackBlackhole::new();

        let single_err = assert_io_err(
            TcpStream::connect_timeout(bh_a.addr(), Duration::from_millis(80)).await,
            ErrorKind::TimedOut,
        );
        assert_eq!(single_err.raw_os_error(), Some(libc::ETIMEDOUT));

        let connector_err = assert_io_err(
            TcpConnector::new()
                .timeout(Some(Duration::from_millis(80)))
                .connect(bh_a.addr())
                .await,
            ErrorKind::TimedOut,
        );
        assert_eq!(connector_err.raw_os_error(), Some(libc::ETIMEDOUT));

        let blackhole_addrs: &[SocketAddr] = &[bh_a.addr(), bh_b.addr()];
        let multi_err = assert_io_err(
            TcpConnector::new()
                .timeout(Some(Duration::from_millis(120)))
                .connect(blackhole_addrs)
                .await,
            ErrorKind::TimedOut,
        );
        assert_eq!(multi_err.raw_os_error(), Some(libc::ETIMEDOUT));
        drop((bh_a, bh_b));
    });
}

/// Creates a listening `AF_UNIX` socket with backlog 1 and saturates its
/// accept queue with non-blocking peer connections so subsequent blocking
/// `UnixStream::connect` calls stay in flight (`Dispatched`) in the kernel
/// until cancelled or the listener is dropped.
fn saturated_unix_listener(
    path: &std::path::Path,
) -> (Socket, Vec<std::os::unix::net::UnixStream>) {
    let listener = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    let sock_addr = SockAddr::unix(path).unwrap();
    listener.bind(&sock_addr).unwrap();
    listener.listen(1).unwrap();

    let mut fillers = Vec::new();
    for _ in 0..64 {
        let client = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        client.set_nonblocking(true).unwrap();
        match client.connect(&sock_addr) {
            Ok(()) => fillers.push(std::os::unix::net::UnixStream::from(client)),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::ConnectionRefused
                ) || err.raw_os_error() == Some(libc::EINPROGRESS) =>
            {
                break;
            }
            Err(err) => panic!("unexpected error saturating unix listener backlog: {err}"),
        }
    }
    assert!(
        !fillers.is_empty(),
        "expected at least one queued connection to saturate unix backlog"
    );
    (listener, fillers)
}

rusty_fork_test! {
    /// Runs in an isolated process so `/proc/self/fd` has zero parallel-thread
    /// noise, dropping 160+ in-flight `TcpStream::connect`,
    /// `TcpStream::connect_timeout`, `TcpConnector::connect`, multi-address
    /// Happy Eyeballs, and `UnixStream::connect` futures across both
    /// `Enqueued` and `Dispatched` states and verifying zero leaked FDs.
    #[test]
    fn connect_drop_and_cancel_leaks_zero_fds() {
        let tmp = TempDir::new("fd-leak");
        let warm_unix_path = tmp.path.join("warm.sock");
        let live_unix_path = tmp.path.join("live.sock");
        let sat_unix_path = tmp.path.join("sat.sock");

        LocalExecutor::default().run(async {
            Timer::new(Duration::from_millis(1)).await;
            {
                let warm_tcp = TcpListener::bind("127.0.0.1:0").unwrap();
                let warm_addr = warm_tcp.local_addr().unwrap();
                let (mut s, mut c) = try_zip(warm_tcp.accept(), TcpStream::connect(warm_addr))
                    .await
                    .unwrap();
                echo_round_trip(&mut c, &mut s).await;
            }
            {
                let warm_unix = UnixListener::bind(&warm_unix_path).unwrap();
                let (s, c) = try_zip(warm_unix.accept(), UnixStream::connect(&warm_unix_path))
                    .await
                    .unwrap();
                drop((s, c));
            }
            Timer::new(Duration::from_millis(10)).await;

            let bh_a = LoopbackBlackhole::new();
            let bh_b = LoopbackBlackhole::new();
            let baseline_fds = count_open_fds();
            let blackhole_a = bh_a.addr();
            let blackhole_b = bh_b.addr();
            let multi_blackhole: &[SocketAddr] = &[blackhole_a, blackhole_b];
            let ka = TcpKeepalive::new()
                .with_time(Duration::from_secs(45))
                .with_interval(Duration::from_secs(10))
                .with_retries(5);
            let connector = TcpConnector::new()
                .nodelay(true)
                .ttl(42)
                .keepalive(Some(ka))
                .timeout(Some(Duration::from_secs(10)));

            for _ in 0..16 {
                let mut fut = Box::pin(TcpStream::connect(blackhole_a));
                assert!(poll_once(&mut fut).await.is_none());
                drop(fut);
            }

            for _ in 0..2 {
                let mut batch = Vec::with_capacity(8);
                for _ in 0..8 {
                    let mut fut = Box::pin(TcpStream::connect(blackhole_a));
                    assert!(poll_once(&mut fut).await.is_none());
                    batch.push(fut);
                }
                Timer::new(Duration::from_millis(2)).await;
                drop(batch);
            }

            {
                let live_tcp = TcpListener::bind("127.0.0.1:0").unwrap();
                let live_addr = live_tcp.local_addr().unwrap();
                for _ in 0..8 {
                    let mut fut = Box::pin(TcpStream::connect(live_addr));
                    assert!(poll_once(&mut fut).await.is_none());
                    drop(fut);
                }
                for _ in 0..2 {
                    let mut batch = Vec::with_capacity(4);
                    for _ in 0..4 {
                        let mut fut = Box::pin(TcpStream::connect(live_addr));
                        assert!(poll_once(&mut fut).await.is_none());
                        batch.push(fut);
                    }
                    yield_now().await;
                    Timer::new(Duration::from_millis(1)).await;
                    drop(batch);
                }
            }

            for _ in 0..16 {
                let mut fut = Box::pin(TcpStream::connect_timeout(
                    blackhole_a,
                    Duration::from_secs(10),
                ));
                assert!(poll_once(&mut fut).await.is_none());
                drop(fut);
            }

            for _ in 0..2 {
                let mut batch = Vec::with_capacity(8);
                for _ in 0..8 {
                    let mut fut = Box::pin(TcpStream::connect_timeout(
                        blackhole_a,
                        Duration::from_secs(10),
                    ));
                    assert!(poll_once(&mut fut).await.is_none());
                    batch.push(fut);
                }
                Timer::new(Duration::from_millis(2)).await;
                drop(batch);
            }

            for _ in 0..16 {
                let mut fut = Box::pin(connector.connect(blackhole_a));
                assert!(poll_once(&mut fut).await.is_none());
                drop(fut);
            }

            for _ in 0..2 {
                let mut batch = Vec::with_capacity(8);
                for _ in 0..8 {
                    let mut fut = Box::pin(connector.connect(blackhole_a));
                    assert!(poll_once(&mut fut).await.is_none());
                    batch.push(fut);
                }
                Timer::new(Duration::from_millis(2)).await;
                drop(batch);
            }

            for _ in 0..16 {
                let mut fut = Box::pin(TcpStream::connect(multi_blackhole));
                assert!(poll_once(&mut fut).await.is_none());
                drop(fut);
            }

            {
                let mut batch = Vec::with_capacity(16);
                for _ in 0..16 {
                    let mut fut = Box::pin(TcpStream::connect_timeout(
                        multi_blackhole,
                        Duration::from_secs(2),
                    ));
                    assert!(poll_once(&mut fut).await.is_none());
                    batch.push(fut);
                }
                Timer::new(Duration::from_millis(265)).await;
                for fut in &mut batch {
                    assert!(poll_once(fut).await.is_none());
                }
                Timer::new(Duration::from_millis(5)).await;
                drop(batch);
            }

            {
                let _live_unix = UnixListener::bind(&live_unix_path).unwrap();
                for _ in 0..16 {
                    let mut fut = Box::pin(UnixStream::connect(&live_unix_path));
                    assert!(poll_once(&mut fut).await.is_none());
                    drop(fut);
                }
            }

            {
                let (sat_listener, sat_fillers) = saturated_unix_listener(&sat_unix_path);
                for _ in 0..2 {
                    let mut batch = Vec::with_capacity(8);
                    for _ in 0..8 {
                        let mut fut = Box::pin(UnixStream::connect(&sat_unix_path));
                        assert!(poll_once(&mut fut).await.is_none());
                        batch.push(fut);
                    }
                    Timer::new(Duration::from_millis(2)).await;
                    drop(batch);
                }
                drop(sat_fillers);
                drop(sat_listener);
            }

            let retire_deadline = Instant::now() + Duration::from_secs(2);
            while count_open_fds() != baseline_fds && Instant::now() < retire_deadline {
                Timer::new(Duration::from_millis(5)).await;
            }
            assert_eq!(
                count_open_fds(),
                baseline_fds,
                "FD count did not return to baseline {baseline_fds} after connect cancellations"
            );

            {
                let fresh_listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let fresh_addr = fresh_listener.local_addr().unwrap();
                let (mut s, mut c) =
                    try_zip(fresh_listener.accept(), TcpStream::connect(fresh_addr))
                        .await
                        .unwrap();
                echo_round_trip(&mut c, &mut s).await;
            }
            Timer::new(Duration::from_millis(10)).await;
            assert_eq!(
                count_open_fds(),
                baseline_fds,
                "FD count drifted after follow-up fresh TcpStream::connect"
            );
            drop((bh_a, bh_b));
        });
    }

    /// Runs in an isolated process verifying that live native async DNS
    /// lookups (UDP + TCP fallback) and 60+ mid-flight cancelled DNS lookups
    /// across eager UDP, dispatched UDP, and dispatched mid-TCP-fallback states
    /// leak zero file descriptors and spawn zero extra OS threads.
    #[test]
    fn dns_mid_flight_cancellation_leaks_zero_fds_and_spawns_zero_os_threads() {
        let (std_udp, std_tcp, mock_addr) = bind_mock_dns_udp_and_tcp();
        let cfg = DnsConfig::custom([mock_addr])
            .timeout(Duration::from_secs(5))
            .attempts(1)
            .use_hosts_file(false)
            .cache_capacity(0);

        LocalExecutorBuilder::default()
            .dns_config(cfg)
            .make()
            .unwrap()
            .run(async move {
                Timer::new(Duration::from_millis(2)).await;
                let udp = UdpSocket::from(Socket::from(std_udp));
                let tcp = glommio_tcp_listener(std_tcp);
                let hold_queries = Rc::new(Cell::new(false));
                let hold_tcp = Rc::new(Cell::new(false));
                let held_dispatched_udp_queries = Rc::new(Cell::new(0usize));
                let held_tcp_queries = Rc::new(Cell::new(0usize));
                let active_tcp_handlers = Rc::new(Cell::new(0usize));

                let udp_task = glommio::spawn_local({
                    let hold_queries = Rc::clone(&hold_queries);
                    let hold_tcp = Rc::clone(&hold_tcp);
                    let held_dispatched_udp_queries = Rc::clone(&held_dispatched_udp_queries);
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
                            if hold_queries.get() {
                                if qname.starts_with("cancel-dispatched-") {
                                    held_dispatched_udp_queries
                                        .set(held_dispatched_udp_queries.get() + 1);
                                }
                                continue;
                            }
                            let mut resp = Message::response(req.metadata.id, OpCode::Query);
                            resp.add_query(q.clone());
                            if hold_tcp.get() && qname.starts_with("cancel-tcp-") {
                                if q.query_type == RecordType::A {
                                    resp.metadata.truncation = true;
                                }
                            } else if qname == "tcp-warm.test." && q.query_type == RecordType::A {
                                resp.metadata.truncation = true;
                            } else if q.query_type == RecordType::A {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(Ipv4Addr::LOCALHOST)),
                                ));
                            }
                            let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                        }
                    }
                });

                let tcp_task = glommio::spawn_local({
                    let hold_tcp = Rc::clone(&hold_tcp);
                    let held_tcp_queries = Rc::clone(&held_tcp_queries);
                    let active_tcp_handlers = Rc::clone(&active_tcp_handlers);
                    async move {
                        loop {
                            let Ok(mut stream) = tcp.accept().await else {
                                break;
                            };
                            if hold_tcp.get() {
                                active_tcp_handlers.set(active_tcp_handlers.get() + 1);
                                let held_tcp_queries = Rc::clone(&held_tcp_queries);
                                let active_tcp_handlers = Rc::clone(&active_tcp_handlers);
                                glommio::spawn_local(async move {
                                    let mut len_buf = [0u8; 2];
                                    if stream.read_exact(&mut len_buf).await.is_ok() {
                                        let len = u16::from_be_bytes(len_buf) as usize;
                                        let mut req_buf = vec![0u8; len];
                                        if stream.read_exact(&mut req_buf).await.is_ok() {
                                            held_tcp_queries.set(held_tcp_queries.get() + 1);
                                            let mut eof = [0u8; 1];
                                            let _ = stream.read(&mut eof).await;
                                        }
                                    }
                                    drop(stream);
                                    active_tcp_handlers.set(active_tcp_handlers.get() - 1);
                                })
                                .detach();
                                continue;
                            }
                            let mut len_buf = [0u8; 2];
                            if stream.read_exact(&mut len_buf).await.is_err() {
                                continue;
                            }
                            let len = u16::from_be_bytes(len_buf) as usize;
                            let mut req_buf = vec![0u8; len];
                            if stream.read_exact(&mut req_buf).await.is_err() {
                                continue;
                            }
                            let Ok(req) = Message::from_vec(&req_buf) else {
                                continue;
                            };
                            let q = req.queries[0].clone();
                            let mut resp = Message::response(req.metadata.id, OpCode::Query);
                            resp.add_query(q.clone());
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::A(A(Ipv4Addr::LOCALHOST)),
                            ));
                            let wire = resp.to_vec().unwrap();
                            let mut framed = Vec::with_capacity(2 + wire.len());
                            framed.extend_from_slice(&(wire.len() as u16).to_be_bytes());
                            framed.extend_from_slice(&wire);
                            let _ = stream.write_all(&framed).await;
                        }
                    }
                });

                let baseline_threads = count_os_threads();
                // Warm up the one-time lazy socket ring before taking the FD
                // baseline so the check below stays strict and cannot mask a
                // 1-FD DNS leak.
                {
                    let (_warm_tx, mut warm_rx) = UnixStream::pair().unwrap();
                    let mut byte = [0u8; 1];
                    assert!(poll_once(warm_rx.read(&mut byte)).await.is_none());
                    Timer::new(Duration::from_millis(1)).await;
                }
                let baseline_fds = count_open_fds();

                let warmed_udp: Vec<SocketAddr> =
                    lookup_host("udp-warm.test:80").await.unwrap().collect();
                assert_eq!(warmed_udp, vec![SocketAddr::from(([127, 0, 0, 1], 80))]);
                let warmed_tcp: Vec<SocketAddr> =
                    lookup_host("tcp-warm.test:80").await.unwrap().collect();
                assert_eq!(warmed_tcp, vec![SocketAddr::from(([127, 0, 0, 1], 80))]);
                Timer::new(Duration::from_millis(10)).await;
                let warm_deadline = Instant::now() + Duration::from_secs(1);
                while count_open_fds() > baseline_fds && Instant::now() < warm_deadline {
                    Timer::new(Duration::from_millis(5)).await;
                }
                assert_eq!(
                    count_open_fds(),
                    baseline_fds,
                    "warm-up leaked FDs (baseline {baseline_fds})"
                );

                hold_queries.set(true);

                for i in 0..24 {
                    let mut fut = Box::pin(lookup_host(format!("cancel-eager-{i}.test:80")));
                    assert!(poll_once(&mut fut).await.is_none());
                    drop(fut);
                }

                for batch_idx in 0..12 {
                    let mut batch = Vec::with_capacity(2);
                    for i in 0..2 {
                        let mut fut = Box::pin(TcpStream::connect(format!(
                            "cancel-dispatched-{batch_idx}-{i}.test:80"
                        )));
                        assert!(poll_once(&mut fut).await.is_none());
                        batch.push(fut);
                    }
                    let expected_udp = (batch_idx + 1) * 4;
                    let udp_wait_deadline = Instant::now() + Duration::from_secs(2);
                    while held_dispatched_udp_queries.get() < expected_udp {
                        assert!(
                            Instant::now() < udp_wait_deadline,
                            "expected {expected_udp} dispatched UDP queries to reach server, got {}",
                            held_dispatched_udp_queries.get()
                        );
                        Timer::new(Duration::from_millis(1)).await;
                    }
                    for fut in &mut batch {
                        assert!(poll_once(fut).await.is_none());
                    }
                    yield_now().await;
                    Timer::new(Duration::from_millis(2)).await;
                    drop(batch);
                }

                hold_queries.set(false);
                hold_tcp.set(true);

                for tcp_batch in 0..4 {
                    let mut tcp_cancel_tasks = Vec::with_capacity(4);
                    for i in 0..4 {
                        let idx = tcp_batch * 4 + i;
                        tcp_cancel_tasks.push(glommio::spawn_local(async move {
                            let _ = lookup_host(format!("cancel-tcp-{idx}.test:80")).await;
                        }));
                    }

                    let expected_tcp = (tcp_batch + 1) * 4;
                    let tcp_wait_deadline = Instant::now() + Duration::from_secs(2);
                    while held_tcp_queries.get() < expected_tcp {
                        assert!(
                            Instant::now() < tcp_wait_deadline,
                            "expected {expected_tcp} mid-TCP-fallback queries to reach server, got {}",
                            held_tcp_queries.get()
                        );
                        Timer::new(Duration::from_millis(2)).await;
                    }
                    Timer::new(Duration::from_millis(5)).await;
                    for task in tcp_cancel_tasks {
                        task.cancel().await;
                    }
                }

                let deadline = Instant::now() + Duration::from_secs(2);
                while (active_tcp_handlers.get() != 0 || count_open_fds() != baseline_fds)
                    && Instant::now() < deadline
                {
                    Timer::new(Duration::from_millis(5)).await;
                }
                assert_eq!(
                    active_tcp_handlers.get(),
                    0,
                    "mock TCP handlers did not observe client EOF after mid-TCP cancellation"
                );
                assert_eq!(
                    count_open_fds(),
                    baseline_fds,
                    "mid-flight UDP/TCP DNS cancellations leaked FDs (baseline {baseline_fds})"
                );
                assert_eq!(
                    count_os_threads(),
                    baseline_threads,
                    "native async DNS must spawn zero extra OS threads"
                );

                udp_task.cancel().await;
                tcp_task.cancel().await;
            });
    }
}

/// Verifies that slow and blackholed native async DNS queries keep a
/// `Placement::Fixed` executor core responsive (`Timer` ticks >= 5 times while
/// DNS is pending), complete cleanly once the mock server replies, and respect
/// `TcpStream::connect_timeout` with `ETIMEDOUT`.
#[test]
fn native_dns_slow_and_blackholed_keeps_pinned_core_responsive() {
    let slow_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let slow_addr = slow_udp.local_addr().unwrap();

    let ex = LocalExecutorBuilder::new(pinned_placement())
        .dns_config(
            DnsConfig::custom([slow_addr])
                .timeout(Duration::from_secs(5))
                .attempts(1)
                .use_hosts_file(false)
                .cache_capacity(0),
        )
        .make()
        .unwrap();

    ex.run(async move {
        let udp = Rc::new(UdpSocket::from(Socket::from(slow_udp)));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = listener.local_addr().unwrap();
        let port = live_addr.port();

        let (release_tx, release_rx) = glommio::channels::local_channel::new_bounded::<()>(2);
        let queries_seen = Rc::new(Cell::new(0usize));

        let dns_task = glommio::spawn_local({
            let udp = Rc::clone(&udp);
            let queries_seen = Rc::clone(&queries_seen);
            async move {
                let mut buf = [0u8; 2048];
                let mut held: Vec<(Message, SocketAddr)> = Vec::new();
                loop {
                    let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    queries_seen.set(queries_seen.get() + 1);
                    let qname = req.queries[0].name.to_ascii().to_ascii_lowercase();
                    if qname == "blackholed.test." {
                        continue;
                    }
                    held.push((req, peer));
                    if held.len() == 2 {
                        let _ = release_rx.recv().await;
                        for (pending_req, pending_peer) in held.drain(..) {
                            let q = pending_req.queries[0].clone();
                            let mut resp =
                                Message::response(pending_req.metadata.id, OpCode::Query);
                            resp.add_query(q.clone());
                            if q.query_type == RecordType::A {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(Ipv4Addr::LOCALHOST)),
                                ));
                            }
                            let _ = udp.send_to(&resp.to_vec().unwrap(), pending_peer).await;
                        }
                    }
                }
            }
        });

        let connect_done = Rc::new(Cell::new(false));
        let connect_task = glommio::spawn_local({
            let connect_done = Rc::clone(&connect_done);
            async move {
                let stream = TcpStream::connect(("gated.test", port)).await.unwrap();
                connect_done.set(true);
                stream
            }
        });

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while queries_seen.get() < 2 {
            assert!(Instant::now() < wait_deadline, "DNS queries never arrived");
            Timer::new(Duration::from_millis(1)).await;
        }

        let mut sibling_ticks = 0usize;
        for _ in 0..5 {
            assert!(
                !connect_done.get(),
                "connect completed before gated DNS released"
            );
            Timer::new(Duration::from_millis(2)).await;
            sibling_ticks += 1;
        }
        assert_eq!(sibling_ticks, 5);

        release_tx.send(()).await.unwrap();
        let (server_res, mut client) =
            futures_lite::future::zip(listener.accept(), connect_task).await;
        let mut server = server_res.unwrap();
        assert!(connect_done.get());
        assert_eq!(client.peer_addr().unwrap(), live_addr);
        echo_round_trip(&mut client, &mut server).await;

        let start = Instant::now();
        let timeout_err = assert_io_err(
            TcpStream::connect_timeout("blackholed.test:80", Duration::from_millis(70)).await,
            ErrorKind::TimedOut,
        );
        assert_eq!(timeout_err.raw_os_error(), Some(libc::ETIMEDOUT));
        assert!(start.elapsed() < Duration::from_millis(350));

        dns_task.cancel().await;
    });
}

/// Verifies parallel `A` + `AAAA` resolution feeding RFC 8305 Happy Eyeballs
/// failover, TC-bit truncated UDP -> TCP fallback, primary-to-secondary
/// nameserver failover, spoofed-TXID rejection, search-domain + `ndots`
/// expansion, and TTL cache hit + expiry against real local mock DNS servers.
#[test]
fn native_dns_happy_eyeballs_tcp_fallback_failover_spoof_search_and_ttl_cache() {
    let servfail_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let servfail_addr = servfail_udp.local_addr().unwrap();
    let (std_udp, std_tcp, good_addr) = bind_mock_dns_udp_and_tcp();

    let cfg = DnsConfig::custom([servfail_addr, good_addr])
        .timeout(Duration::from_millis(250))
        .attempts(2)
        .search_domains(["svc.internal"])
        .ndots(2)
        .use_hosts_file(false)
        .cache_capacity(64);

    let ex = LocalExecutorBuilder::default()
        .dns_config(cfg)
        .make()
        .unwrap();

    ex.run(async move {
        let (v4_listener, blackholes) = bind_live_with_blackholes(1);
        let v4_live = v4_listener.local_addr().unwrap();
        let blackhole_ip = blackholes[0].ip();

        let bad_udp = UdpSocket::from(Socket::from(servfail_udp));
        let good_udp = UdpSocket::from(Socket::from(std_udp));
        let good_tcp = glommio_tcp_listener(std_tcp);

        let servfail_hits = Rc::new(Cell::new(0usize));
        let udp_hits = Rc::new(Cell::new(0usize));
        let tcp_hits = Rc::new(Cell::new(0usize));

        let servfail_task = glommio::spawn_local({
            let servfail_hits = Rc::clone(&servfail_hits);
            async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, peer)) = bad_udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    servfail_hits.set(servfail_hits.get() + 1);
                    let mut resp =
                        Message::error_msg(req.metadata.id, OpCode::Query, ResponseCode::ServFail);
                    resp.add_query(req.queries[0].clone());
                    let _ = bad_udp.send_to(&resp.to_vec().unwrap(), peer).await;
                }
            }
        });

        let good_udp_task = glommio::spawn_local({
            let udp_hits = Rc::clone(&udp_hits);
            async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, peer)) = good_udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    udp_hits.set(udp_hits.get() + 1);
                    let q = req.queries[0].clone();
                    let qname = q.name.to_ascii().to_ascii_lowercase();

                    if qname == "spoofed.ext.test." && q.query_type == RecordType::A {
                        let mut spoof =
                            Message::response(req.metadata.id.wrapping_add(7), OpCode::Query);
                        spoof.add_query(q.clone());
                        spoof.add_answer(Record::from_rdata(
                            q.name.clone(),
                            60,
                            RData::A(A(Ipv4Addr::new(198, 51, 100, 99))),
                        ));
                        let _ = good_udp.send_to(&spoof.to_vec().unwrap(), peer).await;
                    }

                    let mut resp = Message::response(req.metadata.id, OpCode::Query);
                    resp.add_query(q.clone());
                    match (qname.as_str(), q.query_type) {
                        ("dual.ext.test.", RecordType::AAAA) => {
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::AAAA(AAAA(Ipv6Addr::LOCALHOST)),
                            ));
                        }
                        ("dual.ext.test.", RecordType::A) => {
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
                        }
                        ("trunc.ext.test.", RecordType::A) => {
                            resp.metadata.truncation = true;
                        }
                        ("spoofed.ext.test.", RecordType::A) => {
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::A(A(Ipv4Addr::new(127, 0, 0, 42))),
                            ));
                        }
                        ("api.v1.svc.internal.", RecordType::A) => {
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::A(A(Ipv4Addr::new(127, 0, 0, 55))),
                            ));
                        }
                        ("short-ttl.ext.test.", RecordType::A) => {
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                1,
                                RData::A(A(Ipv4Addr::new(127, 0, 0, 77))),
                            ));
                        }
                        ("short-ttl.ext.test.", RecordType::AAAA) => {
                            resp.add_authority(Record::from_rdata(
                                Name::from_ascii("ext.test.").unwrap(),
                                1,
                                RData::SOA(SOA::new(
                                    Name::from_ascii("ns.ext.test.").unwrap(),
                                    Name::from_ascii("admin.ext.test.").unwrap(),
                                    1,
                                    3600,
                                    600,
                                    86400,
                                    1,
                                )),
                            ));
                        }
                        _ => {
                            resp.metadata.response_code = ResponseCode::NXDomain;
                        }
                    }
                    let _ = good_udp.send_to(&resp.to_vec().unwrap(), peer).await;
                }
            }
        });

        let good_tcp_task = glommio::spawn_local({
            let tcp_hits = Rc::clone(&tcp_hits);
            async move {
                loop {
                    let Ok(mut stream) = good_tcp.accept().await else {
                        break;
                    };
                    let mut len_buf = [0u8; 2];
                    if stream.read_exact(&mut len_buf).await.is_err() {
                        continue;
                    }
                    let len = u16::from_be_bytes(len_buf) as usize;
                    let mut req_buf = vec![0u8; len];
                    if stream.read_exact(&mut req_buf).await.is_err() {
                        continue;
                    }
                    let Ok(req) = Message::from_vec(&req_buf) else {
                        continue;
                    };
                    tcp_hits.set(tcp_hits.get() + 1);
                    let q = req.queries[0].clone();
                    let mut resp = Message::response(req.metadata.id, OpCode::Query);
                    resp.add_query(q.clone());
                    resp.add_answer(Record::from_rdata(
                        q.name.clone(),
                        60,
                        RData::A(A(Ipv4Addr::new(127, 0, 0, 10))),
                    ));
                    resp.add_answer(Record::from_rdata(
                        q.name.clone(),
                        60,
                        RData::A(A(Ipv4Addr::new(127, 0, 0, 11))),
                    ));
                    let wire = resp.to_vec().unwrap();
                    let mut framed = Vec::with_capacity(2 + wire.len());
                    framed.extend_from_slice(&(wire.len() as u16).to_be_bytes());
                    framed.extend_from_slice(&wire);
                    let _ = stream.write_all(&framed).await;
                }
            }
        });

        let (mut server, mut client) = try_zip(
            v4_listener.accept(),
            TcpStream::connect_timeout(("dual.ext.test", v4_live.port()), Duration::from_secs(2)),
        )
        .await
        .unwrap();
        assert_eq!(client.peer_addr().unwrap(), v4_live);
        assert!(servfail_hits.get() >= 1);
        echo_round_trip(&mut client, &mut server).await;
        drop(blackholes);

        let trunc_addrs: Vec<SocketAddr> =
            lookup_host("trunc.ext.test:443").await.unwrap().collect();
        assert_eq!(
            trunc_addrs,
            vec![
                SocketAddr::from(([127, 0, 0, 10], 443)),
                SocketAddr::from(([127, 0, 0, 11], 443)),
            ]
        );
        assert_eq!(tcp_hits.get(), 1);

        let spoofed_addrs: Vec<SocketAddr> =
            lookup_host("spoofed.ext.test:80").await.unwrap().collect();
        assert_eq!(spoofed_addrs, vec![SocketAddr::from(([127, 0, 0, 42], 80))]);

        let search_addrs: Vec<SocketAddr> = lookup_host("api.v1:8080").await.unwrap().collect();
        assert_eq!(
            search_addrs,
            vec![SocketAddr::from(([127, 0, 0, 55], 8080))]
        );

        let ttl_first: Vec<SocketAddr> = lookup_host("short-ttl.ext.test:80")
            .await
            .unwrap()
            .collect();
        assert_eq!(ttl_first, vec![SocketAddr::from(([127, 0, 0, 77], 80))]);
        let hits_after_first = udp_hits.get();

        let ttl_cached: Vec<SocketAddr> = lookup_host("short-ttl.ext.test:81")
            .await
            .unwrap()
            .collect();
        assert_eq!(ttl_cached, vec![SocketAddr::from(([127, 0, 0, 77], 81))]);
        assert_eq!(
            udp_hits.get(),
            hits_after_first,
            "second lookup within TTL must be served from shard cache"
        );

        Timer::new(Duration::from_millis(1150)).await;
        let ttl_expired: Vec<SocketAddr> = lookup_host("short-ttl.ext.test:82")
            .await
            .unwrap()
            .collect();
        assert_eq!(ttl_expired, vec![SocketAddr::from(([127, 0, 0, 77], 82))]);
        assert!(
            udp_hits.get() > hits_after_first,
            "lookup after 1s TTL expiry must re-query upstream DNS"
        );

        servfail_task.cancel().await;
        good_udp_task.cancel().await;
        good_tcp_task.cancel().await;
    });
}

/// Verifies that a continuous flood of spoofed/mismatched-TXID UDP packets
/// cannot bypass `DnsConfig::timeout` or starve sibling latency-sensitive
/// timers on a `Placement::Fixed` executor core.
#[test]
fn native_dns_spoofed_udp_flood_respects_deadline_and_keeps_core_responsive() {
    let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mock_addr = mock_udp.local_addr().unwrap();
    let flood_udp = mock_udp.try_clone().unwrap();

    let cfg = DnsConfig::custom([mock_addr])
        .timeout(Duration::from_millis(120))
        .attempts(1)
        .use_hosts_file(false)
        .cache_capacity(0);

    let ex = LocalExecutorBuilder::new(pinned_placement())
        .dns_config(cfg)
        .make()
        .unwrap();

    ex.run(async move {
        let udp = UdpSocket::from(Socket::from(mock_udp));
        let stop_flood = Arc::new(AtomicBool::new(false));
        let flood_started = Arc::new(AtomicBool::new(false));
        let spoof_sent = Arc::new(AtomicUsize::new(0));
        let lookup_pending = Rc::new(Cell::new(true));
        let sibling_ticks = Rc::new(Cell::new(0usize));
        let ticker_stop = Rc::new(Cell::new(false));

        let ticker_tq = glommio::executor().create_task_queue(
            Shares::default(),
            Latency::Matters(Duration::from_millis(5)),
            "dns-flood-ticker",
        );
        let ticker_task = glommio::spawn_local_into(
            {
                let flood_started = Arc::clone(&flood_started);
                let lookup_pending = Rc::clone(&lookup_pending);
                let sibling_ticks = Rc::clone(&sibling_ticks);
                let ticker_stop = Rc::clone(&ticker_stop);
                async move {
                    while !ticker_stop.get() {
                        let flooding_before = flood_started.load(Ordering::Acquire);
                        Timer::new(Duration::from_millis(5)).await;
                        if flooding_before && lookup_pending.get() {
                            sibling_ticks.set(sibling_ticks.get() + 1);
                        }
                    }
                }
            },
            ticker_tq,
        )
        .unwrap();

        let flood_thread: Rc<std::cell::RefCell<Option<std::thread::JoinHandle<()>>>> =
            Rc::new(std::cell::RefCell::new(None));

        let receiver_task = glommio::spawn_local({
            let stop_flood = Arc::clone(&stop_flood);
            let flood_started = Arc::clone(&flood_started);
            let spoof_sent = Arc::clone(&spoof_sent);
            let flood_thread = Rc::clone(&flood_thread);
            async move {
                let mut buf = [0u8; 2048];
                let mut targets: Vec<(SocketAddr, Vec<u8>)> = Vec::with_capacity(2);
                while targets.len() < 2 {
                    let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                        return;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    let q = req.queries[0].clone();
                    let mut spoof =
                        Message::response(req.metadata.id.wrapping_add(1), OpCode::Query);
                    spoof.add_query(q.clone());
                    spoof.add_answer(Record::from_rdata(
                        q.name,
                        60,
                        RData::A(A(Ipv4Addr::new(198, 51, 100, 13))),
                    ));
                    targets.push((peer, spoof.to_vec().unwrap()));
                }

                let handle = std::thread::spawn(move || {
                    while !stop_flood.load(Ordering::Relaxed) {
                        for (peer, wire) in &targets {
                            if flood_udp.send_to(wire, peer).is_ok() {
                                spoof_sent.fetch_add(1, Ordering::Relaxed);
                                flood_started.store(true, Ordering::Release);
                            }
                        }
                    }
                });
                *flood_thread.borrow_mut() = Some(handle);
            }
        });

        let start = Instant::now();
        let lookup_res = lookup_host("flood.test:80").await;
        lookup_pending.set(false);
        let elapsed = start.elapsed();

        stop_flood.store(true, Ordering::Relaxed);
        ticker_stop.set(true);
        receiver_task.cancel().await;
        if let Some(handle) = flood_thread.borrow_mut().take() {
            let _ = handle.join();
        }
        ticker_task.cancel().await;

        let err = assert_io_err(lookup_res.map(|_| ()), ErrorKind::TimedOut);
        assert_eq!(
            err.get_ref().and_then(|e| e.downcast_ref::<DnsError>()),
            Some(&DnsError::Timeout)
        );
        assert!(
            elapsed >= Duration::from_millis(95),
            "spoofed UDP flood timed out unexpectedly early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(750),
            "spoofed UDP flood bypassed deadline: {elapsed:?}"
        );
        assert!(
            flood_started.load(Ordering::Acquire),
            "expected spoofed UDP flood thread to send packets during pending lookup"
        );
        assert!(
            spoof_sent.load(Ordering::Relaxed) >= 50,
            "expected sustained spoofed UDP packet flood, sent {}",
            spoof_sent.load(Ordering::Relaxed)
        );
        assert!(
            sibling_ticks.get() >= 3,
            "spoofed UDP flood starved sibling timer ticks strictly during flood (got {})",
            sibling_ticks.get()
        );
    });
}

/// Verifies RFC 8305 §3 incremental `AAAA`/`A` resolution delay: when a mock
/// DNS server replies immediately to `A` (`127.0.0.1`) while blackholing
/// `AAAA` with a 5 s DNS attempt timeout, `TcpStream::connect_timeout(...,
/// 300 ms)` waits ~50 ms and connects cleanly over IPv4 instead of timing out.
/// Also verifies zero Resolution Delay when `AAAA` returns `NoData` immediately
/// or returns IPv6 first while `A` is blackholed.
#[test]
fn rfc8305_resolution_delay_connects_ipv4_while_aaaa_blackholed() {
    let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mock_addr = mock_udp.local_addr().unwrap();

    let cfg = DnsConfig::custom([mock_addr])
        .timeout(Duration::from_secs(5))
        .attempts(1)
        .use_hosts_file(false)
        .cache_capacity(0);

    let ex = LocalExecutorBuilder::default()
        .dns_config(cfg)
        .make()
        .unwrap();

    ex.run(async move {
        let udp = UdpSocket::from(Socket::from(mock_udp));
        let a_seen = Rc::new(Cell::new(0usize));
        let aaaa_seen = Rc::new(Cell::new(0usize));

        let dns_task = glommio::spawn_local({
            let a_seen = Rc::clone(&a_seen);
            let aaaa_seen = Rc::clone(&aaaa_seen);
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
                    match q.query_type {
                        RecordType::A => a_seen.set(a_seen.get() + 1),
                        RecordType::AAAA => aaaa_seen.set(aaaa_seen.get() + 1),
                        _ => {}
                    }

                    match (qname.as_str(), q.query_type) {
                        ("v4-fast-v6-blackhole.test.", RecordType::AAAA) => {
                            continue;
                        }
                        ("v4-fast-v6-blackhole.test.", RecordType::A) => {
                            let mut resp = Message::response(req.metadata.id, OpCode::Query);
                            resp.add_query(q.clone());
                            resp.add_answer(Record::from_rdata(
                                q.name,
                                60,
                                RData::A(A(Ipv4Addr::LOCALHOST)),
                            ));
                            let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                        }
                        ("v4-only-fast.test.", RecordType::A) => {
                            let mut resp = Message::response(req.metadata.id, OpCode::Query);
                            resp.add_query(q.clone());
                            resp.add_answer(Record::from_rdata(
                                q.name,
                                60,
                                RData::A(A(Ipv4Addr::LOCALHOST)),
                            ));
                            let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                        }
                        ("v4-only-fast.test.", RecordType::AAAA) => {
                            let mut resp = Message::response(req.metadata.id, OpCode::Query);
                            resp.add_query(q);
                            let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                        }
                        ("v6-fast-v4-blackhole.test.", RecordType::A) => {
                            continue;
                        }
                        ("v6-fast-v4-blackhole.test.", RecordType::AAAA) => {
                            let mut resp = Message::response(req.metadata.id, OpCode::Query);
                            resp.add_query(q.clone());
                            resp.add_answer(Record::from_rdata(
                                q.name,
                                60,
                                RData::AAAA(AAAA(Ipv6Addr::LOCALHOST)),
                            ));
                            let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                        }
                        _ => {
                            let mut resp = Message::error_msg(
                                req.metadata.id,
                                OpCode::Query,
                                ResponseCode::NXDomain,
                            );
                            resp.add_query(q);
                            let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                        }
                    }
                }
            }
        });

        let v4_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let v4_addr = v4_listener.local_addr().unwrap();

        let start = Instant::now();
        let (mut server, mut client) = try_zip(
            v4_listener.accept(),
            TcpStream::connect_timeout(
                ("v4-fast-v6-blackhole.test", v4_addr.port()),
                Duration::from_millis(300),
            ),
        )
        .await
        .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(client.peer_addr().unwrap(), v4_addr);
        assert!(
            a_seen.get() >= 1 && aaaa_seen.get() >= 1,
            "expected concurrent A and AAAA queries (A={}, AAAA={})",
            a_seen.get(),
            aaaa_seen.get()
        );
        assert!(
            elapsed >= Duration::from_millis(40) && elapsed < Duration::from_millis(220),
            "expected ~50ms RFC 8305 resolution delay then IPv4 connect, elapsed={elapsed:?}"
        );
        echo_round_trip(&mut client, &mut server).await;

        let fast_start = Instant::now();
        let (mut server2, mut client2) = try_zip(
            v4_listener.accept(),
            TcpStream::connect_timeout(
                ("v4-only-fast.test", v4_addr.port()),
                Duration::from_millis(300),
            ),
        )
        .await
        .unwrap();
        let fast_elapsed = fast_start.elapsed();
        assert_eq!(client2.peer_addr().unwrap(), v4_addr);
        assert!(
            fast_elapsed < Duration::from_millis(40),
            "immediate AAAA NoData must bypass 50ms resolution delay, elapsed={fast_elapsed:?}"
        );
        echo_round_trip(&mut client2, &mut server2).await;

        match TcpListener::bind("[::1]:0") {
            Ok(v6_listener) => {
                let v6_addr = v6_listener.local_addr().unwrap();
                let v6_start = Instant::now();
                let (mut v6_server, mut v6_client) = try_zip(
                    v6_listener.accept(),
                    TcpStream::connect_timeout(
                        ("v6-fast-v4-blackhole.test", v6_addr.port()),
                        Duration::from_millis(300),
                    ),
                )
                .await
                .unwrap();
                let v6_elapsed = v6_start.elapsed();
                assert_eq!(v6_client.peer_addr().unwrap(), v6_addr);
                assert!(
                    v6_elapsed < Duration::from_millis(40),
                    "immediate AAAA reply must start IPv6 connect without waiting for blackholed A, elapsed={v6_elapsed:?}"
                );
                echo_round_trip(&mut v6_client, &mut v6_server).await;
            }
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EADDRNOTAVAIL | libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT)
                ) => {}
            Err(err) => panic!("unexpected IPv6 loopback bind error: {err:?}"),
        }

        dns_task.cancel().await;
    });
}

/// Verifies that `LocalExecutorPoolBuilder::dns_config` propagates the
/// configured `DnsConfig` to every pool shard, resolving hostnames via the
/// configured upstream mock DNS server with independent shard-local caching.
#[test]
fn executor_pool_builder_dns_config_routes_all_shards_to_configured_resolver() {
    let std_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mock_addr = std_udp.local_addr().unwrap();
    std_udp
        .set_read_timeout(Some(Duration::from_millis(10)))
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let query_count = Arc::new(AtomicUsize::new(0));
    let server_thread = std::thread::spawn({
        let stop = Arc::clone(&stop);
        let query_count = Arc::clone(&query_count);
        move || {
            let mut buf = [0u8; 2048];
            while !stop.load(Ordering::Relaxed) {
                let Ok((n, peer)) = std_udp.recv_from(&mut buf) else {
                    continue;
                };
                let Ok(req) = Message::from_vec(&buf[..n]) else {
                    continue;
                };
                query_count.fetch_add(1, Ordering::Relaxed);
                let q = req.queries[0].clone();
                let qname = q.name.to_ascii().to_ascii_lowercase();
                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                resp.add_query(q.clone());
                if qname == "pool-shard.test." && q.query_type == RecordType::A {
                    resp.add_answer(Record::from_rdata(
                        q.name,
                        60,
                        RData::A(A(Ipv4Addr::new(127, 0, 0, 88))),
                    ));
                } else if qname == "pool-shard.test." && q.query_type == RecordType::AAAA {
                    resp.add_authority(Record::from_rdata(
                        Name::from_ascii("test.").unwrap(),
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
                    ));
                } else {
                    resp.metadata.response_code = ResponseCode::NXDomain;
                }
                let _ = std_udp.send_to(&resp.to_vec().unwrap(), peer);
            }
        }
    });

    let cfg = DnsConfig::custom([mock_addr])
        .timeout(Duration::from_secs(2))
        .attempts(1)
        .use_hosts_file(false)
        .cache_capacity(64);

    let handles = LocalExecutorPoolBuilder::new(PoolPlacement::Unbound(2))
        .dns_config(cfg)
        .on_all_shards(|| async {
            let first: Vec<SocketAddr> =
                lookup_host("pool-shard.test:8080").await.unwrap().collect();
            assert_eq!(first, vec![SocketAddr::from(([127, 0, 0, 88], 8080))]);

            let cached: Vec<SocketAddr> =
                lookup_host("pool-shard.test:8081").await.unwrap().collect();
            assert_eq!(cached, vec![SocketAddr::from(([127, 0, 0, 88], 8081))]);
        })
        .expect("failed to spawn executor pool");

    for res in handles.join_all() {
        res.expect("pool shard panicked");
    }

    stop.store(true, Ordering::Relaxed);
    server_thread
        .join()
        .expect("mock DNS server thread panicked");

    assert_eq!(
        query_count.load(Ordering::Relaxed),
        4,
        "expected exactly 1 A + 1 AAAA query per shard across 2 shards (cached on second lookup)"
    );
}

/// Verifies explicit `DnsConfig::system()` and `DnsConfig::default()`
/// executor configurations using RFC 6761 `localhost` / `*.localhost` and
/// literal IP addresses with zero external network traffic.
#[test]
fn dns_config_system_and_default_with_rfc6761_localhost_and_literals() {
    assert_eq!(DnsConfig::system(), DnsConfig::default());

    for cfg in [DnsConfig::system(), DnsConfig::default()] {
        LocalExecutorBuilder::default()
            .dns_config(cfg)
            .make()
            .unwrap()
            .run(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let port = addr.port();

                let lit: Vec<SocketAddr> = lookup_host(addr).await.unwrap().collect();
                assert_eq!(lit, vec![addr]);

                let local_addrs: Vec<SocketAddr> =
                    lookup_host(("localhost", port)).await.unwrap().collect();
                assert!(local_addrs.contains(&addr));
                assert!(local_addrs.iter().all(|a| a.ip().is_loopback()));

                let sub_addrs: Vec<SocketAddr> = lookup_host(format!("svc.localhost:{port}"))
                    .await
                    .unwrap()
                    .collect();
                assert!(sub_addrs.contains(&addr));
                assert!(sub_addrs.iter().all(|a| a.ip().is_loopback()));

                let (mut server, mut client) =
                    try_zip(listener.accept(), TcpStream::connect(("localhost", port)))
                        .await
                        .unwrap();
                assert_eq!(client.peer_addr().unwrap(), addr);
                echo_round_trip(&mut client, &mut server).await;

                let (mut server2, mut client2) = try_zip(
                    listener.accept(),
                    TcpStream::connect(format!("api.localhost:{port}")),
                )
                .await
                .unwrap();
                assert_eq!(client2.peer_addr().unwrap(), addr);
                echo_round_trip(&mut client2, &mut server2).await;
            });
    }
}

/// Generic user helper forwarding an arbitrary `glommio::net::ToSocketAddrs`
/// address to `lookup_host`, `TcpStream::connect`, and `TcpConnector::connect`.
async fn connect_via<A: ToSocketAddrs + Copy>(
    listener: &TcpListener,
    connector: &TcpConnector,
    addr: A,
) {
    let resolved: Vec<SocketAddr> = lookup_host(addr).await.unwrap().collect();
    assert!(!resolved.is_empty());

    let (mut s1, mut c1) = try_zip(listener.accept(), TcpStream::connect(addr))
        .await
        .unwrap();
    echo_round_trip(&mut c1, &mut s1).await;

    let (mut s2, mut c2) = try_zip(listener.accept(), connector.connect(addr))
        .await
        .unwrap();
    echo_round_trip(&mut c2, &mut s2).await;
}

/// Generic single-ownership helpers verifying non-`Copy` `ToSocketAddrs`
/// types (`String`, `(String, u16)`) forward cleanly without extra bounds.
async fn lookup_via<A: ToSocketAddrs>(addr: A) -> Vec<SocketAddr> {
    lookup_host(addr).await.unwrap().collect()
}

async fn stream_connect_via<A: ToSocketAddrs>(addr: A) -> glommio::Result<TcpStream> {
    TcpStream::connect(addr).await
}

async fn connector_connect_via<A: ToSocketAddrs>(
    connector: &TcpConnector,
    addr: A,
) -> glommio::Result<TcpStream> {
    connector.connect(addr).await
}

async fn udp_connect_via<A: ToSocketAddrs>(sock: &UdpSocket, addr: A) -> glommio::Result<()> {
    sock.connect(addr).await
}

async fn verify_udp_connect_via<A: ToSocketAddrs>(
    udp_recv: &UdpSocket,
    expected_peer: SocketAddr,
    addr: A,
    payload: &[u8],
) {
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp_connect_via(&sender, addr).await.unwrap();
    assert_eq!(sender.peer_addr().unwrap(), expected_peer);
    assert_eq!(sender.send(payload).await.unwrap(), payload.len());
    let mut buf = [0u8; 16];
    let (n, from) = udp_recv.recv_from(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], payload);
    assert_eq!(from, sender.local_addr().unwrap());
}

async fn udp_send_to_via<A: ToSocketAddrs>(
    sock: &UdpSocket,
    buf: &[u8],
    addr: A,
) -> glommio::Result<usize> {
    sock.send_to(buf, addr).await
}

/// Verifies external user code written generically over
/// `glommio::net::ToSocketAddrs` compiles and works across `lookup_host`,
/// `TcpStream::connect`, `TcpConnector::connect`, `UdpSocket::connect`, and
/// `UdpSocket::send_to`.
#[test]
fn generic_to_socket_addrs_forwarding() {
    LocalExecutor::default().run(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let addr_str = format!("127.0.0.1:{port}");
        let addr_slice: &[SocketAddr] = &[addr];
        let connector = TcpConnector::new().nodelay(true);

        connect_via(&listener, &connector, addr).await;
        connect_via(&listener, &connector, addr_str.as_str()).await;
        connect_via(&listener, &connector, ("127.0.0.1", port)).await;
        connect_via(&listener, &connector, addr_slice).await;

        assert_eq!(lookup_via(addr_str.clone()).await, vec![addr]);
        let (mut s1, mut c1) = try_zip(listener.accept(), stream_connect_via(addr_str.clone()))
            .await
            .unwrap();
        echo_round_trip(&mut c1, &mut s1).await;

        let (mut s2, mut c2) = try_zip(
            listener.accept(),
            connector_connect_via(&connector, (String::from("127.0.0.1"), port)),
        )
        .await
        .unwrap();
        echo_round_trip(&mut c2, &mut s2).await;

        let udp_recv = UdpSocket::bind("127.0.0.1:0").unwrap();
        let udp_addr = udp_recv.local_addr().unwrap();
        let udp_port = udp_addr.port();
        let udp_str = format!("127.0.0.1:{udp_port}");
        let udp_host = String::from("127.0.0.1");
        let udp_slice: &[SocketAddr] = &[udp_addr];

        verify_udp_connect_via(&udp_recv, udp_addr, udp_addr, b"c1").await;
        verify_udp_connect_via(&udp_recv, udp_addr, udp_str.as_str(), b"c2").await;
        verify_udp_connect_via(&udp_recv, udp_addr, udp_str.clone(), b"c3").await;
        verify_udp_connect_via(&udp_recv, udp_addr, (&udp_host, udp_port), b"c4").await;
        verify_udp_connect_via(&udp_recv, udp_addr, (udp_host.clone(), udp_port), b"c5").await;
        verify_udp_connect_via(&udp_recv, udp_addr, udp_slice, b"c6").await;

        let udp_sender = UdpSocket::bind("127.0.0.1:0").unwrap();

        assert_eq!(
            udp_send_to_via(&udp_sender, b"u1", udp_addr).await.unwrap(),
            2
        );
        assert_eq!(
            udp_send_to_via(&udp_sender, b"u2", udp_str.as_str())
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            udp_send_to_via(&udp_sender, b"u3", udp_str.clone())
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            udp_send_to_via(&udp_sender, b"u4", (&udp_host, udp_port))
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            udp_send_to_via(&udp_sender, b"u5", (udp_host, udp_port))
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            udp_send_to_via(&udp_sender, b"u6", udp_slice)
                .await
                .unwrap(),
            2
        );
        let mut buf = [0u8; 8];
        for expected in [b"u1", b"u2", b"u3", b"u4", b"u5", b"u6"] {
            let (n, _) = udp_recv.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], expected);
        }
    });
}

/// Verifies external `DnsError` downcasting (`NoRecords`, `ServerFailure`,
/// `Timeout`, `NoNameservers`, `Unreachable`), RFC 6761 `localhost` /
/// `*.localhost` (including IDN `日本語.localhost`) zero-DNS short-circuiting,
/// non-ASCII UTF-8 hostnames without panicking, and WHATWG numeric-host
/// rejection versus valid digit-leading hostnames with a search list
/// configured.
#[test]
fn dns_error_downcasting_rfc6761_localhost_and_whatwg_numeric_forms() {
    let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mock_addr = mock_udp.local_addr().unwrap();

    let cfg = DnsConfig::custom([mock_addr])
        .timeout(Duration::from_millis(80))
        .attempts(1)
        .search_domains(["search.test"])
        .ndots(1)
        .use_hosts_file(false)
        .cache_capacity(0);

    LocalExecutorBuilder::default()
        .dns_config(cfg)
        .make()
        .unwrap()
        .run(async move {
            let udp = UdpSocket::from(Socket::from(mock_udp));
            let query_count = Rc::new(Cell::new(0usize));
            let dns_task = glommio::spawn_local({
                let query_count = Rc::clone(&query_count);
                async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                            break;
                        };
                        let Ok(req) = Message::from_vec(&buf[..n]) else {
                            continue;
                        };
                        query_count.set(query_count.get() + 1);
                        let q = req.queries[0].clone();
                        let qname = q.name.to_ascii().to_ascii_lowercase();
                        let mut resp = Message::response(req.metadata.id, OpCode::Query);
                        resp.add_query(q.clone());
                        match (qname.as_str(), q.query_type) {
                            ("timeout.ext.test.", _) => continue,
                            ("servfail.ext.test.", _) => {
                                resp.metadata.response_code = ResponseCode::ServFail;
                            }
                            ("1password.com.", RecordType::A)
                            | ("3m.com.", RecordType::A)
                            | ("123.example.com.", RecordType::A)
                            | ("example.com.", RecordType::A) => {
                                resp.add_answer(Record::from_rdata(
                                    q.name,
                                    60,
                                    RData::A(A(Ipv4Addr::new(127, 0, 0, 91))),
                                ));
                            }
                            ("1password.com.", RecordType::AAAA)
                            | ("3m.com.", RecordType::AAAA)
                            | ("123.example.com.", RecordType::AAAA)
                            | ("example.com.", RecordType::AAAA) => {}
                            _ => {
                                resp.metadata.response_code = ResponseCode::NXDomain;
                            }
                        }
                        let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                }
            });

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let live_addr = listener.local_addr().unwrap();
            let port = live_addr.port();

            for host in [
                "localhost",
                "LOCALHOST.",
                "api.localhost",
                "a.b.localhost.",
                "日本語.localhost",
                "日本語.localhost.",
            ] {
                let addrs: Vec<SocketAddr> = lookup_host((host, port)).await.unwrap().collect();
                assert_eq!(
                    addrs,
                    vec![
                        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
                    ],
                    "unexpected RFC 6761 resolution for {host}"
                );
            }
            let (mut s, mut c) = try_zip(
                listener.accept(),
                TcpStream::connect(("sub.localhost", port)),
            )
            .await
            .unwrap();
            echo_round_trip(&mut c, &mut s).await;
            let (mut s_idn, mut c_idn) = try_zip(
                listener.accept(),
                TcpStream::connect(("日本語.localhost", port)),
            )
            .await
            .unwrap();
            echo_round_trip(&mut c_idn, &mut s_idn).await;
            assert_eq!(
                query_count.get(),
                0,
                "RFC 6761 localhost and *.localhost must issue zero DNS queries"
            );

            for bad_str in [
                "127.1:80",
                "0x7f.0.0.1:80",
                "2130706433:80",
                "1.2.3.4.5:80",
                "127.0.0.1.:80",
                "::1:1",
            ] {
                assert_io_err(lookup_host(bad_str).await, ErrorKind::InvalidInput);
                assert_io_err(TcpStream::connect(bad_str).await, ErrorKind::InvalidInput);
            }
            for bad_host in [
                "127.1",
                "0x7f.0.0.1",
                "2130706433",
                "1.2.3.4.5",
                "127.0.0.1.",
            ] {
                assert_io_err(lookup_host((bad_host, 80)).await, ErrorKind::InvalidInput);
                assert_io_err(
                    TcpStream::connect((bad_host, 80)).await,
                    ErrorKind::InvalidInput,
                );
            }
            assert_eq!(
                query_count.get(),
                0,
                "WHATWG numeric forms and malformed IPv6 must fail locally with zero DNS queries"
            );

            for utf8_host in ["日本語.jp", "aélocalhost", "münchen.de"] {
                let before = query_count.get();
                let err = assert_io_err(lookup_host((utf8_host, 80)).await, ErrorKind::Other);
                assert_eq!(
                    err.get_ref().and_then(|e| e.downcast_ref::<DnsError>()),
                    Some(&DnsError::NoRecords),
                    "expected NoRecords for non-localhost UTF-8 host {utf8_host:?}"
                );
                assert!(
                    query_count.get() > before,
                    "non-localhost UTF-8 host {utf8_host:?} must query upstream DNS without panicking"
                );
            }

            for valid_host in ["1password.com", "3m.com", "123.example.com", "example.com."] {
                let before = query_count.get();
                let addrs: Vec<SocketAddr> =
                    lookup_host((valid_host, 8080)).await.unwrap().collect();
                assert_eq!(addrs, vec![SocketAddr::from(([127, 0, 0, 91], 8080))]);
                assert!(
                    query_count.get() > before,
                    "{valid_host} must query upstream DNS"
                );
            }

            let no_rec_lookup =
                assert_io_err(lookup_host("missing.ext.test:80").await, ErrorKind::Other);
            assert_eq!(
                no_rec_lookup
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::NoRecords)
            );
            let no_rec_conn = assert_io_err(
                TcpStream::connect("missing.ext.test:80").await,
                ErrorKind::Other,
            );
            assert_eq!(
                no_rec_conn
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::NoRecords)
            );

            let sf_lookup =
                assert_io_err(lookup_host("servfail.ext.test:80").await, ErrorKind::Other);
            assert_eq!(
                sf_lookup
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::ServerFailure {
                    server: mock_addr,
                    rcode: u16::from(ResponseCode::ServFail),
                })
            );
            let sf_conn = assert_io_err(
                TcpStream::connect("servfail.ext.test:80").await,
                ErrorKind::Other,
            );
            assert_eq!(
                sf_conn.get_ref().and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::ServerFailure {
                    server: mock_addr,
                    rcode: u16::from(ResponseCode::ServFail),
                })
            );

            let to_lookup = assert_io_err(
                lookup_host("timeout.ext.test:80").await,
                ErrorKind::TimedOut,
            );
            assert_eq!(
                to_lookup
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::Timeout)
            );
            let to_conn = assert_io_err(
                TcpStream::connect("timeout.ext.test:80").await,
                ErrorKind::TimedOut,
            );
            assert_eq!(
                to_conn.get_ref().and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::Timeout)
            );

            dns_task.cancel().await;
        });

    LocalExecutorBuilder::default()
        .dns_config(DnsConfig::custom([]).use_hosts_file(false))
        .make()
        .unwrap()
        .run(async {
            let ns_lookup = assert_io_err(
                lookup_host("no-ns.ext.test:80").await,
                ErrorKind::InvalidInput,
            );
            assert_eq!(
                ns_lookup
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::NoNameservers)
            );
            let ns_conn = assert_io_err(
                TcpStream::connect("no-ns.ext.test:80").await,
                ErrorKind::InvalidInput,
            );
            assert_eq!(
                ns_conn.get_ref().and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::NoNameservers)
            );
        });

    let ephemeral_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let closed_ns = ephemeral_udp.local_addr().unwrap();
    drop(ephemeral_udp);

    LocalExecutorBuilder::default()
        .dns_config(
            DnsConfig::custom([closed_ns])
                .timeout(Duration::from_millis(500))
                .attempts(1)
                .use_hosts_file(false)
                .cache_capacity(0),
        )
        .make()
        .unwrap()
        .run(async move {
            let unreach_lookup = assert_io_err(
                lookup_host("unreachable.ext.test:80").await,
                ErrorKind::ConnectionRefused,
            );
            assert_eq!(
                unreach_lookup
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::Unreachable { server: closed_ns })
            );
            let unreach_conn = assert_io_err(
                TcpStream::connect("unreachable.ext.test:80").await,
                ErrorKind::ConnectionRefused,
            );
            assert_eq!(
                unreach_conn
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::Unreachable { server: closed_ns })
            );
        });
}

/// Verifies Happy Eyeballs fast failover past refused addresses while an older
/// blackholed attempt remains pending (`[blackhole, refused, refused, live]`
/// in `< 500 ms`) and `TcpStream::connect` search-domain continuation on
/// `SERVFAIL` vs immediate stop on `ConnectionRefused`.
#[test]
fn happy_eyeballs_fast_failover_and_search_servfail_continuation() {
    let mock_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mock_addr = mock_udp.local_addr().unwrap();

    LocalExecutorBuilder::default()
        .dns_config(
            DnsConfig::custom([mock_addr])
                .search_domains(["a.test", "b.test"])
                .ndots(1)
                .timeout(Duration::from_secs(2))
                .attempts(1)
                .use_hosts_file(false)
                .cache_capacity(0),
        )
        .make()
        .unwrap()
        .run(async move {
            let bh = LoopbackBlackhole::new();
            let (_g1, refused1) = closed_loopback_v4();
            let (_g2, refused2) = closed_loopback_v4();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let live = listener.local_addr().unwrap();
            let addrs: &[SocketAddr] = &[bh.addr(), refused1, refused2, live];

            let start = Instant::now();
            let (mut server, mut client) = try_zip(
                listener.accept(),
                TcpStream::connect_timeout(addrs, Duration::from_secs(2)),
            )
            .await
            .unwrap();
            let elapsed = start.elapsed();
            assert_eq!(client.peer_addr().unwrap(), live);
            assert!(
                elapsed < Duration::from_millis(500),
                "expected ~250ms fast failover past refused addresses, elapsed={elapsed:?}"
            );
            echo_round_trip(&mut client, &mut server).await;
            drop(bh);

            let udp = UdpSocket::from(Socket::from(mock_udp));
            let refused_b_hits = Rc::new(Cell::new(0usize));
            let dns_task = glommio::spawn_local({
                let refused_b_hits = Rc::clone(&refused_b_hits);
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
                            ("host.a.test.", _) => {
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
                                refused_b_hits.set(refused_b_hits.get() + 1);
                            }
                            _ => {
                                resp.metadata.response_code = ResponseCode::NXDomain;
                            }
                        }
                        let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                }
            });

            let (mut s2, mut c2) =
                try_zip(listener.accept(), TcpStream::connect(("host", live.port())))
                    .await
                    .unwrap();
            assert_eq!(c2.peer_addr().unwrap(), live);
            echo_round_trip(&mut c2, &mut s2).await;

            assert_io_err(
                TcpStream::connect(("refused", refused1.port())).await,
                ErrorKind::ConnectionRefused,
            );
            assert_eq!(
                refused_b_hits.get(),
                0,
                "must not continue to b.test after a.test resolved and connect failed"
            );

            dns_task.cancel().await;
        });
}
