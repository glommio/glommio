//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! External integration tests exercising the full TCP connect lifecycle from
//! outside the crate: IPv4/IPv6 literal fast paths, multi-address RFC 8305
//! Happy Eyeballs failover, non-blocking off-core DNS resolution, connect
//! cancellation/drop FD-leak safety, native `TcpKeepalive` verified via both
//! glommio APIs and raw `libc::getsockopt`, and `TcpConnector` options and
//! `ErrorKind` preservation.

use futures_lite::{
    future::{poll_once, yield_now, zip},
    io::{AsyncReadExt, AsyncWriteExt},
};
use glommio::{
    net::{
        lookup_host, TcpConnector, TcpKeepalive, TcpListener, TcpListenerBuilder, TcpStream,
        UnixListener, UnixStream,
    },
    timer::Timer,
    GlommioError, LocalExecutor, LocalExecutorBuilder, Placement,
};
use rusty_fork::rusty_fork_test;
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    cell::Cell,
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    os::fd::{AsRawFd, RawFd},
    path::PathBuf,
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

/// Unroutable test-net address used to hold outbound TCP connects in flight.
const BLACKHOLE_A: &str = "10.255.255.1:80";

/// Second unroutable address used for multi-address Happy Eyeballs tests.
const BLACKHOLE_B: &str = "10.255.255.2:80";

/// Unique counter for temporary test directory names within a process.
static TMP_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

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

/// Returns an IPv4 loopback address whose port is not currently listening.
fn closed_loopback_v4() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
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
        let closed_addr = closed_loopback_v4();
        let addrs: &[SocketAddr] = &[closed_addr, live_addr];

        let start = Instant::now();
        let mut client = TcpStream::connect(addrs).await.unwrap();
        let elapsed = start.elapsed();
        let mut server = listener.accept().await.unwrap();
        assert_eq!(client.peer_addr().unwrap(), live_addr);
        assert!(
            elapsed < Duration::from_millis(200),
            "TcpStream::connect failover took {elapsed:?}"
        );
        echo_round_trip(&mut client, &mut server).await;
        drop((client, server));

        let start = Instant::now();
        let mut client = TcpStream::connect_timeout(addrs, Duration::from_secs(5))
            .await
            .unwrap();
        let elapsed = start.elapsed();
        let mut server = listener.accept().await.unwrap();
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
        let mut client = connector.connect(addrs).await.unwrap();
        let elapsed = start.elapsed();
        let mut server = listener.accept().await.unwrap();
        assert_eq!(client.peer_addr().unwrap(), live_addr);
        assert!(client.nodelay().unwrap());
        assert!(
            elapsed < Duration::from_millis(200),
            "TcpConnector::connect failover took {elapsed:?}"
        );
        echo_round_trip(&mut client, &mut server).await;
        drop((client, server));

        let blackholed: SocketAddr = BLACKHOLE_A.parse().unwrap();
        let mut client =
            TcpStream::connect_timeout(&[blackholed, live_addr][..], Duration::from_secs(2))
                .await
                .unwrap();
        let mut server = listener.accept().await.unwrap();
        assert_eq!(client.peer_addr().unwrap(), live_addr);
        echo_round_trip(&mut client, &mut server).await;
        drop((client, server));

        let closed_1 = closed_loopback_v4();
        let closed_2 = closed_loopback_v4();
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

/// Verifies asynchronous hostname resolution of `"localhost"` via
/// `lookup_host` and `TcpStream::connect` while a sibling `Timer` task keeps
/// ticking on the same pinned executor core.
#[test]
fn non_blocking_dns_resolution_with_sibling_timer() {
    let ex = LocalExecutorBuilder::new(pinned_placement())
        .make()
        .unwrap();
    ex.run(async {
        let initial_addrs: Vec<SocketAddr> = lookup_host(("localhost", 0))
            .await
            .expect("resolving localhost must succeed")
            .collect();
        assert!(
            !initial_addrs.is_empty(),
            "localhost must resolve to at least one address"
        );
        assert!(initial_addrs.iter().all(|a| a.ip().is_loopback()));

        let bind_addr = if initial_addrs.iter().any(SocketAddr::is_ipv4) {
            "127.0.0.1:0"
        } else {
            "[::1]:0"
        };
        let listener = TcpListener::bind(bind_addr).unwrap();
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
            let resolved: Vec<SocketAddr> =
                lookup_host(("localhost", port)).await.unwrap().collect();
            assert!(!resolved.is_empty());
            assert!(
                resolved
                    .iter()
                    .all(|a| a.ip().is_loopback() && a.port() == port),
                "unexpected localhost resolution: {resolved:?}"
            );

            let (server_res, client_res) =
                zip(listener.accept(), TcpStream::connect(("localhost", port))).await;
            let (mut server, mut client) = (server_res.unwrap(), client_res.unwrap());
            assert_eq!(client.peer_addr().unwrap(), live_addr);
            echo_round_trip(&mut client, &mut server).await;
            attempts += 1;
        }

        let str_resolved: Vec<SocketAddr> = lookup_host(format!("localhost:{port}"))
            .await
            .unwrap()
            .collect();
        assert!(str_resolved.contains(&live_addr));

        let (server_res, client_res) = zip(
            listener.accept(),
            TcpStream::connect_timeout(format!("localhost:{port}"), Duration::from_secs(5)),
        )
        .await;
        let (mut server, mut client) = (server_res.unwrap(), client_res.unwrap());
        echo_round_trip(&mut client, &mut server).await;

        stop.set(true);
        ticker.await;
        assert!(
            ticks.get() >= 5,
            "expected sibling timer ticks >= 5, got {}",
            ticks.get()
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

        let (server_res, client_res) = zip(listener.accept(), TcpStream::connect(addr)).await;
        let (_server, stream) = (server_res.unwrap(), client_res.unwrap());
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
        let (accepted_res, _client_res) = zip(listener.accept(), TcpStream::connect(addr)).await;
        let accepted = accepted_res.unwrap();
        assert_keepalive_exact(
            accepted.as_raw_fd(),
            accepted.keepalive().unwrap(),
            Some((45, 10, 5)),
        );

        listener.set_keepalive(None).unwrap();
        assert_keepalive_exact(listener.as_raw_fd(), listener.keepalive().unwrap(), None);
        let (accepted_off_res, _client_res) =
            zip(listener.accept(), TcpStream::connect(addr)).await;
        let accepted_off = accepted_off_res.unwrap();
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
        let (built_accepted_res, _client_res) =
            zip(built_listener.accept(), TcpStream::connect(built_addr)).await;
        let built_accepted = built_accepted_res.unwrap();
        assert_keepalive_exact(
            built_accepted.as_raw_fd(),
            built_accepted.keepalive().unwrap(),
            Some((45, 10, 5)),
        );

        let connector = TcpConnector::new().keepalive(Some(ka));
        let (server_res, client_res) = zip(listener.accept(), connector.connect(addr)).await;
        let (_server, conn_stream) = (server_res.unwrap(), client_res.unwrap());
        assert_keepalive_exact(
            conn_stream.as_raw_fd(),
            conn_stream.keepalive().unwrap(),
            Some((45, 10, 5)),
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
            let (server_res, client_res) = zip(listener.accept(), connector.connect(addr)).await;
            let (mut server, mut client) = (server_res.unwrap(), client_res.unwrap());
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

        let no_nagle_off = TcpConnector::new().nodelay(false);
        let (server_res, client_res) = zip(listener.accept(), no_nagle_off.connect(addr)).await;
        let (_server, client) = (server_res.unwrap(), client_res.unwrap());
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

        let single_err = assert_io_err(
            TcpStream::connect_timeout(BLACKHOLE_A, Duration::from_millis(80)).await,
            ErrorKind::TimedOut,
        );
        assert_eq!(single_err.raw_os_error(), Some(libc::ETIMEDOUT));

        let connector_err = assert_io_err(
            TcpConnector::new()
                .timeout(Some(Duration::from_millis(80)))
                .connect(BLACKHOLE_A)
                .await,
            ErrorKind::TimedOut,
        );
        assert_eq!(connector_err.raw_os_error(), Some(libc::ETIMEDOUT));

        let blackhole_addrs: &[SocketAddr] =
            &[BLACKHOLE_A.parse().unwrap(), BLACKHOLE_B.parse().unwrap()];
        let multi_err = assert_io_err(
            TcpConnector::new()
                .timeout(Some(Duration::from_millis(120)))
                .connect(blackhole_addrs)
                .await,
            ErrorKind::TimedOut,
        );
        assert_eq!(multi_err.raw_os_error(), Some(libc::ETIMEDOUT));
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
                let (s, c) = zip(warm_tcp.accept(), TcpStream::connect(warm_addr)).await;
                let (mut s, mut c) = (s.unwrap(), c.unwrap());
                echo_round_trip(&mut c, &mut s).await;
            }
            {
                let warm_unix = UnixListener::bind(&warm_unix_path).unwrap();
                let (s, c) = zip(warm_unix.accept(), UnixStream::connect(&warm_unix_path)).await;
                drop((s.unwrap(), c.unwrap()));
            }
            Timer::new(Duration::from_millis(10)).await;

            let baseline_fds = count_open_fds();
            let blackhole_a: SocketAddr = BLACKHOLE_A.parse().unwrap();
            let blackhole_b: SocketAddr = BLACKHOLE_B.parse().unwrap();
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
                let (s, c) = zip(fresh_listener.accept(), TcpStream::connect(fresh_addr)).await;
                let (mut s, mut c) = (s.unwrap(), c.unwrap());
                echo_round_trip(&mut c, &mut s).await;
            }
            Timer::new(Duration::from_millis(10)).await;
            assert_eq!(
                count_open_fds(),
                baseline_fds,
                "FD count drifted after follow-up fresh TcpStream::connect"
            );
        });
    }
}
