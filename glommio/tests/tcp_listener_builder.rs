//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! The TCP listener options as a dependent crate reaches them.
//!
//! `TcpListener::bind` sets `SO_REUSEPORT`, so any socket of the same user
//! can join its port. `TcpListenerBuilder` can turn that off, and since a
//! listener without `SO_REUSEPORT` needs `SO_REUSEADDR` to be restarted over
//! its own `TIME_WAIT` connections, it sets that too, as `std` does.

use futures_lite::io::AsyncWriteExt;
use glommio::{
    net::{TcpKeepalive, TcpListener, TcpListenerBuilder, UdpSocket},
    timer::sleep,
    GlommioError, LocalExecutor,
};
use socket2::SockRef;
use std::{
    cell::Cell,
    io::{ErrorKind, Read},
    net::{SocketAddr, ToSocketAddrs as StdToSocketAddrs},
    process::Command,
    time::{Duration, Instant},
};

fn kind<T>(result: glommio::Result<T>) -> ErrorKind {
    match result {
        Ok(_) => panic!("the bind succeeded"),
        Err(GlommioError::IoError(err)) => err.kind(),
        Err(err) => panic!("not an I/O error: {err}"),
    }
}

/// The kernel caps a listen backlog at `net.core.somaxconn`.
fn somaxconn() -> u32 {
    std::fs::read_to_string("/proc/sys/net/core/somaxconn")
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// The accept queue limit the kernel holds for the listener on `port`, which
/// `ss` prints as the Send-Q of a listening socket.
fn listen_backlog(port: u16) -> u32 {
    let out = Command::new("ss")
        .args(["-H", "-l", "-t", "-n", &format!("sport = :{port}")])
        .output()
        .expect("ss from iproute2 is needed to read a listen backlog");
    assert!(out.status.success(), "ss failed: {out:?}");
    let out = String::from_utf8(out.stdout).unwrap();
    let mut lines = out.lines();
    let line = lines.next().expect("ss listed no listener");
    assert!(lines.next().is_none(), "ss listed several listeners: {out}");
    line.split_whitespace().nth(2).unwrap().parse().unwrap()
}

/// Whether a socket bound to local `port` on IPv4 is in `TIME_WAIT`.
fn time_wait_on(port: u16) -> bool {
    let table = std::fs::read_to_string("/proc/net/tcp").unwrap();
    table.lines().skip(1).any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let local_port = fields[1].rsplit(':').next().unwrap();
        u16::from_str_radix(local_port, 16).unwrap() == port && fields[3] == "06"
    })
}

#[test]
fn a_listener_without_reuse_port_keeps_its_port_to_itself() {
    LocalExecutor::default().run(async {
        let owner = TcpListenerBuilder::new()
            .reuse_port(false)
            .bind("127.0.0.1:0")
            .unwrap();
        assert!(!SockRef::from(&owner).reuse_port().unwrap());
        let addr = owner.local_addr().unwrap();

        assert_eq!(kind(TcpListener::bind(addr)), ErrorKind::AddrInUse);
        assert_eq!(
            kind(TcpListenerBuilder::new().reuse_port(false).bind(addr)),
            ErrorKind::AddrInUse
        );
    });
}

#[test]
fn default_listeners_share_a_port_with_reuse_address_set() {
    LocalExecutor::default().run(async {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = first.local_addr().unwrap();
        let second = TcpListener::bind(addr).unwrap();
        let third = TcpListenerBuilder::new().bind(addr).unwrap();

        for listener in [&first, &second, &third] {
            let sock = SockRef::from(listener);
            assert!(sock.reuse_port().unwrap());
            assert!(sock.reuse_address().unwrap());
            assert_eq!(listener.local_addr().unwrap(), addr);
        }
    });
}

#[test]
fn a_listener_without_reuse_port_rebinds_over_its_time_wait() {
    LocalExecutor::default().run(async {
        let exclusive = TcpListenerBuilder::new().reuse_port(false);
        let listener = exclusive.bind("127.0.0.1:0").unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();

        let mut client = std::net::TcpStream::connect(addr).unwrap();
        let mut server = listener.accept().await.unwrap();
        server.close().await.unwrap();
        drop(server);
        assert_eq!(client.read(&mut [0u8; 8]).unwrap(), 0);
        drop(client);
        drop(listener);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !time_wait_on(addr.port()) {
            assert!(
                Instant::now() < deadline,
                "the server side never reached TIME_WAIT"
            );
            sleep(Duration::from_millis(5)).await;
        }

        assert_eq!(
            kind(exclusive.reuse_address(false).bind(addr)),
            ErrorKind::AddrInUse,
            "TIME_WAIT did not hold the port, so this test shows nothing"
        );
        let again = exclusive.bind(addr).unwrap();
        assert_eq!(again.local_addr().unwrap(), addr);
    });
}

#[test]
fn the_backlog_reaches_listen() {
    LocalExecutor::default().run(async {
        let default = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = default.local_addr().unwrap().port();
        assert_eq!(listen_backlog(port), 1024.min(somaxconn()));

        let built = TcpListenerBuilder::new().bind("127.0.0.1:0").unwrap();
        let port = built.local_addr().unwrap().port();
        assert_eq!(listen_backlog(port), 1024.min(somaxconn()));

        let small = TcpListenerBuilder::new()
            .backlog(37)
            .bind("127.0.0.1:0")
            .unwrap();
        let port = small.local_addr().unwrap().port();
        assert_eq!(listen_backlog(port), 37);

        let huge = TcpListenerBuilder::new()
            .backlog(u32::MAX)
            .bind("127.0.0.1:0")
            .unwrap();
        let port = huge.local_addr().unwrap().port();
        assert_eq!(listen_backlog(port), somaxconn());
    });
}

/// Regression: verifies multi-address `bind` failover from outside the crate
/// across `TcpListener::bind`, `TcpListenerBuilder::bind` (confirming
/// `reuse_port(false)`, `keepalive`, and `backlog(37)` reach the kernel on the
/// fallback address), and `UdpSocket::bind` (confirming port-0 post-bind
/// `SO_REUSEPORT`), plus empty-slice `InvalidInput` and keepalive
/// pre-validation ordering.
#[test]
fn multi_address_bind_failover_preserves_builder_options_and_backlog() {
    LocalExecutor::default().run(async {
        let tcp_holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let occupied_tcp = tcp_holder.local_addr().unwrap();
        let udp_holder = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let occupied_udp = udp_holder.local_addr().unwrap();
        let free: SocketAddr = "127.0.0.1:0".parse().unwrap();

        let ka = TcpKeepalive::new()
            .with_time(Duration::from_secs(45))
            .with_interval(Duration::from_secs(10))
            .with_retries(5);
        let built = TcpListenerBuilder::new()
            .reuse_port(false)
            .keepalive(Some(ka))
            .backlog(37)
            .bind(&[occupied_tcp, free][..])
            .unwrap();
        let built_addr = built.local_addr().unwrap();
        assert_ne!(built_addr, occupied_tcp);
        assert!(!SockRef::from(&built).reuse_port().unwrap());
        assert_eq!(built.keepalive().unwrap(), Some(ka));
        assert_eq!(listen_backlog(built_addr.port()), 37.min(somaxconn()));

        let default_tcp = TcpListener::bind(&[occupied_tcp, free][..]).unwrap();
        assert_ne!(default_tcp.local_addr().unwrap(), occupied_tcp);
        assert!(SockRef::from(&default_tcp).reuse_port().unwrap());

        let udp = UdpSocket::bind(&[occupied_udp, free][..]).unwrap();
        let udp_addr = udp.local_addr().unwrap();
        assert_ne!(udp_addr, occupied_udp);
        assert!(SockRef::from(&udp).reuse_port().unwrap());
        let udp_peer = UdpSocket::bind(udp_addr).unwrap();
        assert_eq!(udp_peer.local_addr().unwrap(), udp_addr);

        let empty: &[SocketAddr] = &[];
        assert_eq!(kind(TcpListener::bind(empty)), ErrorKind::InvalidInput);
        assert_eq!(
            kind(TcpListenerBuilder::new().bind(empty)),
            ErrorKind::InvalidInput
        );
        assert_eq!(kind(UdpSocket::bind(empty)), ErrorKind::InvalidInput);

        struct SpyAddrs<'a>(&'a Cell<bool>);

        impl StdToSocketAddrs for SpyAddrs<'_> {
            type Iter = std::option::IntoIter<SocketAddr>;

            fn to_socket_addrs(&self) -> std::io::Result<Self::Iter> {
                self.0.set(true);
                Ok(Some("127.0.0.1:0".parse().unwrap()).into_iter())
            }
        }

        let resolved = Cell::new(false);
        assert_eq!(
            kind(
                TcpListenerBuilder::new()
                    .keepalive(Some(TcpKeepalive::new().with_retries(0)))
                    .bind(SpyAddrs(&resolved))
            ),
            ErrorKind::InvalidInput
        );
        assert!(
            !resolved.get(),
            "TcpListenerBuilder::bind must reject invalid TcpKeepalive before calling to_socket_addrs"
        );
    });
}
