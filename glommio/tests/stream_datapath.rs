//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! External integration tests exercising the TCP and Unix stream uninitialized
//! read (`poll_read_uninit`, `read_uninit`, `poll_read_vec`, `read_vec`, and
//! `bytes`-gated `poll_read_buf` / `read_buf`) and vectored write
//! (`write_all_vectored`) APIs across full streams and split halves.

use futures_lite::{
    future::{poll_fn, poll_once, zip},
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
};
use glommio::{
    net::{Preallocated, TcpListener, TcpStream, UnixStream},
    LocalExecutor, LocalExecutorBuilder, Placement, RecvBuffers,
};
use std::{
    io::{self, IoSlice},
    mem::MaybeUninit,
    net::Shutdown,
};

/// Probes whether `IORING_POLL_ADD_MULTI` is enabled and accepted by this kernel,
/// matching the runtime's own probe (including `GLOMMIO_DISABLE_URING_OPS=POLL_ADD_MULTI`).
fn poll_multi_enabled() -> bool {
    if std::env::var("GLOMMIO_DISABLE_URING_OPS").is_ok_and(|raw| {
        raw.split(',')
            .any(|op| op.trim().eq_ignore_ascii_case("POLL_ADD_MULTI"))
    }) {
        return false;
    }
    let Ok(efd) = nix::sys::eventfd::EventFd::from_value_and_flags(
        1,
        nix::sys::eventfd::EfdFlags::EFD_CLOEXEC,
    ) else {
        return false;
    };
    let Ok(mut ring) = io_uring::IoUring::new(2) else {
        return false;
    };
    use std::os::unix::io::AsRawFd;
    let entry =
        io_uring::opcode::PollAdd::new(io_uring::types::Fd(efd.as_raw_fd()), libc::POLLIN as u32)
            .multi(true)
            .build()
            .user_data(1);
    // SAFETY: `PollAdd` carries no user-space buffer pointers, `ring` is local
    // and exclusively owned, and `ring` is explicitly dropped before `efd`.
    unsafe {
        if ring.submission().push(&entry).is_err() {
            drop(ring);
            return false;
        }
    }
    loop {
        match ring.submit() {
            Ok(_) => break,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                drop(ring);
                return false;
            }
        }
    }
    let supported = matches!(
        ring.completion().next(),
        Some(cqe) if cqe.result() >= 0 && io_uring::cqueue::more(cqe.flags())
    );
    drop(ring);
    drop(efd);
    supported
}

/// Creates a connected Unix socket pair whose peer is a standard blocking
/// `std::os::unix::net::UnixStream` (usable from OS threads or synchronously
/// without going through the glommio reactor) and whose local end is a
/// glommio [`UnixStream`].
fn unix_pair_std_peer() -> (std::os::unix::net::UnixStream, UnixStream) {
    use std::os::unix::io::{FromRawFd, IntoRawFd};

    let (std_tx, std_rx) = std::os::unix::net::UnixStream::pair().unwrap();
    // SAFETY: `std_rx.into_raw_fd()` transfers unique ownership of a valid,
    // open Unix stream socket descriptor directly into `UnixStream::from_raw_fd`.
    let rx = unsafe { UnixStream::from_raw_fd(std_rx.into_raw_fd()) };
    (std_tx, rx)
}

/// Creates a connected loopback TCP stream pair `(server, client)`.
async fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (server, client) = zip(listener.accept(), TcpStream::connect(addr)).await;
    (server.unwrap(), client.unwrap())
}

/// Exercises `poll_read_uninit`, `read_uninit`, `poll_read_vec`, `read_vec`,
/// `write_all_vectored`, and (with `bytes`) `poll_read_buf` / `read_buf` on
/// `TcpStream`, `TcpReadHalf`, and `TcpWriteHalf` from outside the crate.
///
/// The `MaybeUninit::assume_init` calls on `buf[..n]` and `buf[n..]` are sound
/// because `buf` is pre-filled with `0xAA` sentinel bytes, `poll_read_uninit`
/// initializes `buf[..n]`, and leaves the unread tail `buf[n..]` untouched.
#[test]
fn tcp_stream_and_halves_datapath_apis() {
    LocalExecutor::default().run(async {
        let (mut server, mut client) = tcp_pair().await;

        let mut bufs = [
            IoSlice::new(&[]),
            IoSlice::new(b"tcp-"),
            IoSlice::new(&[]),
            IoSlice::new(b"poll"),
        ];
        client.write_all_vectored(&mut bufs).await.unwrap();

        let mut got = Vec::new();
        while got.len() < 8 {
            let mut raw = [MaybeUninit::new(0xAAu8); 16];
            let n = poll_fn(|cx| server.poll_read_uninit(cx, &mut raw))
                .await
                .unwrap();
            assert!(n > 0);
            for slot in &raw[..n] {
                got.push(unsafe { slot.assume_init() });
            }
            for tail in &raw[n..] {
                assert_eq!(unsafe { tail.assume_init() }, 0xAA);
            }
        }
        assert_eq!(&got, b"tcp-poll");

        let mut bufs = [IoSlice::new(b"read-"), IoSlice::new(b"uninit")];
        client.write_all_vectored(&mut bufs).await.unwrap();
        got.clear();
        while got.len() < 11 {
            let mut raw = [MaybeUninit::<u8>::uninit(); 16];
            let slice = server.read_uninit(&mut raw).await.unwrap();
            assert!(!slice.is_empty());
            got.extend_from_slice(slice);
        }
        assert_eq!(&got, b"read-uninit");

        client.write_all(b"poll-vec").await.unwrap();
        let mut vec_buf = Vec::with_capacity(32);
        while vec_buf.len() < 8 {
            let n = poll_fn(|cx| server.poll_read_vec(cx, &mut vec_buf))
                .await
                .unwrap();
            assert!(n > 0);
        }
        assert_eq!(&vec_buf, b"poll-vec");

        client.write_all(b"-read-vec").await.unwrap();
        while vec_buf.len() < 17 {
            let n = server.read_vec(&mut vec_buf).await.unwrap();
            assert!(n > 0);
        }
        assert_eq!(&vec_buf, b"poll-vec-read-vec");

        #[cfg(feature = "bytes")]
        {
            let mut bm = bytes::BytesMut::with_capacity(32);
            client.write_all(b"poll-buf").await.unwrap();
            while bm.len() < 8 {
                let n = poll_fn(|cx| server.poll_read_buf(cx, &mut bm))
                    .await
                    .unwrap();
                assert!(n > 0);
            }
            assert_eq!(&bm[..], b"poll-buf");

            client.write_all(b"-read-buf").await.unwrap();
            while bm.len() < 17 {
                let n = server.read_buf(&mut bm).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&bm[..], b"poll-buf-read-buf");
        }

        let (mut rx, _server_tx) = server.split();
        let (_client_rx, mut tx) = client.split();

        let mut half_bufs = [
            IoSlice::new(&[]),
            IoSlice::new(b"half-"),
            IoSlice::new(b"poll"),
        ];
        tx.write_all_vectored(&mut half_bufs).await.unwrap();
        got.clear();
        while got.len() < 9 {
            let mut raw = [MaybeUninit::new(0xAAu8); 16];
            let n = poll_fn(|cx| rx.poll_read_uninit(cx, &mut raw))
                .await
                .unwrap();
            assert!(n > 0);
            for slot in &raw[..n] {
                got.push(unsafe { slot.assume_init() });
            }
            for tail in &raw[n..] {
                assert_eq!(unsafe { tail.assume_init() }, 0xAA);
            }
        }
        assert_eq!(&got, b"half-poll");

        let mut half_bufs = [IoSlice::new(b"half-"), IoSlice::new(b"uninit")];
        tx.write_all_vectored(&mut half_bufs).await.unwrap();
        got.clear();
        while got.len() < 11 {
            let mut raw = [MaybeUninit::<u8>::uninit(); 16];
            let slice = rx.read_uninit(&mut raw).await.unwrap();
            assert!(!slice.is_empty());
            got.extend_from_slice(slice);
        }
        assert_eq!(&got, b"half-uninit");

        tx.write_all(b"half-pvec").await.unwrap();
        vec_buf.clear();
        while vec_buf.len() < 9 {
            let n = poll_fn(|cx| rx.poll_read_vec(cx, &mut vec_buf))
                .await
                .unwrap();
            assert!(n > 0);
        }
        assert_eq!(&vec_buf, b"half-pvec");

        tx.write_all(b"-rvec").await.unwrap();
        while vec_buf.len() < 14 {
            let n = rx.read_vec(&mut vec_buf).await.unwrap();
            assert!(n > 0);
        }
        assert_eq!(&vec_buf, b"half-pvec-rvec");

        #[cfg(feature = "bytes")]
        {
            let mut bm = bytes::BytesMut::with_capacity(32);
            tx.write_all(b"half-pbuf").await.unwrap();
            while bm.len() < 9 {
                let n = poll_fn(|cx| rx.poll_read_buf(cx, &mut bm)).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&bm[..], b"half-pbuf");

            tx.write_all(b"-rbuf").await.unwrap();
            while bm.len() < 14 {
                let n = rx.read_buf(&mut bm).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&bm[..], b"half-pbuf-rbuf");
        }

        tx.shutdown().await.unwrap();
        let mut eof_buf = [MaybeUninit::<u8>::uninit(); 8];
        assert!(rx.read_uninit(&mut eof_buf).await.unwrap().is_empty());
    });
}

/// Exercises `poll_read_uninit`, `read_uninit`, `poll_read_vec`, `read_vec`,
/// `write_all_vectored`, and (with `bytes`) `poll_read_buf` / `read_buf` on
/// `UnixStream`, `UnixReadHalf`, and `UnixWriteHalf` from outside the crate.
///
/// The `MaybeUninit::assume_init` calls on `buf[..n]` and `buf[n..]` are sound
/// because `buf` is pre-filled with `0x55` sentinel bytes, `poll_read_uninit`
/// initializes `buf[..n]`, and leaves the unread tail `buf[n..]` untouched.
#[test]
fn unix_stream_and_halves_datapath_apis() {
    LocalExecutor::default().run(async {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();

        let mut bufs = [
            IoSlice::new(&[]),
            IoSlice::new(b"unix-"),
            IoSlice::new(&[]),
            IoSlice::new(b"poll"),
        ];
        writer.write_all_vectored(&mut bufs).await.unwrap();

        let mut got = Vec::new();
        while got.len() < 9 {
            let mut raw = [MaybeUninit::new(0x55u8); 16];
            let n = poll_fn(|cx| reader.poll_read_uninit(cx, &mut raw))
                .await
                .unwrap();
            assert!(n > 0);
            for slot in &raw[..n] {
                got.push(unsafe { slot.assume_init() });
            }
            for tail in &raw[n..] {
                assert_eq!(unsafe { tail.assume_init() }, 0x55);
            }
        }
        assert_eq!(&got, b"unix-poll");

        let mut bufs = [IoSlice::new(b"unix-"), IoSlice::new(b"uninit")];
        writer.write_all_vectored(&mut bufs).await.unwrap();
        got.clear();
        while got.len() < 11 {
            let mut raw = [MaybeUninit::<u8>::uninit(); 16];
            let slice = reader.read_uninit(&mut raw).await.unwrap();
            assert!(!slice.is_empty());
            got.extend_from_slice(slice);
        }
        assert_eq!(&got, b"unix-uninit");

        writer.write_all(b"unix-pvec").await.unwrap();
        let mut vec_buf = Vec::with_capacity(24);
        while vec_buf.len() < 9 {
            let n = poll_fn(|cx| reader.poll_read_vec(cx, &mut vec_buf))
                .await
                .unwrap();
            assert!(n > 0);
        }
        assert_eq!(&vec_buf, b"unix-pvec");

        writer.write_all(b"-rvec").await.unwrap();
        while vec_buf.len() < 14 {
            let n = reader.read_vec(&mut vec_buf).await.unwrap();
            assert!(n > 0);
        }
        assert_eq!(&vec_buf, b"unix-pvec-rvec");

        #[cfg(feature = "bytes")]
        {
            let mut bm = bytes::BytesMut::with_capacity(32);
            writer.write_all(b"unix-pbuf").await.unwrap();
            while bm.len() < 9 {
                let n = poll_fn(|cx| reader.poll_read_buf(cx, &mut bm))
                    .await
                    .unwrap();
                assert!(n > 0);
            }
            assert_eq!(&bm[..], b"unix-pbuf");

            writer.write_all(b"-rbuf").await.unwrap();
            while bm.len() < 14 {
                let n = reader.read_buf(&mut bm).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&bm[..], b"unix-pbuf-rbuf");
        }

        let (mut rx, _reader_tx) = reader.split();
        let (_writer_rx, mut tx) = writer.split();

        let mut half_bufs = [IoSlice::new(b"uhalf-"), IoSlice::new(b"poll")];
        tx.write_all_vectored(&mut half_bufs).await.unwrap();
        got.clear();
        while got.len() < 10 {
            let mut raw = [MaybeUninit::new(0x55u8); 16];
            let n = poll_fn(|cx| rx.poll_read_uninit(cx, &mut raw))
                .await
                .unwrap();
            assert!(n > 0);
            for slot in &raw[..n] {
                got.push(unsafe { slot.assume_init() });
            }
            for tail in &raw[n..] {
                assert_eq!(unsafe { tail.assume_init() }, 0x55);
            }
        }
        assert_eq!(&got, b"uhalf-poll");

        let mut half_bufs = [IoSlice::new(b"uhalf-"), IoSlice::new(b"uninit")];
        tx.write_all_vectored(&mut half_bufs).await.unwrap();
        got.clear();
        while got.len() < 12 {
            let mut raw = [MaybeUninit::<u8>::uninit(); 16];
            let slice = rx.read_uninit(&mut raw).await.unwrap();
            assert!(!slice.is_empty());
            got.extend_from_slice(slice);
        }
        assert_eq!(&got, b"uhalf-uninit");

        tx.write_all(b"uhalf-pvec").await.unwrap();
        vec_buf.clear();
        while vec_buf.len() < 10 {
            let n = poll_fn(|cx| rx.poll_read_vec(cx, &mut vec_buf))
                .await
                .unwrap();
            assert!(n > 0);
        }
        assert_eq!(&vec_buf, b"uhalf-pvec");

        tx.write_all(b"-rvec").await.unwrap();
        while vec_buf.len() < 15 {
            let n = rx.read_vec(&mut vec_buf).await.unwrap();
            assert!(n > 0);
        }
        assert_eq!(&vec_buf, b"uhalf-pvec-rvec");

        #[cfg(feature = "bytes")]
        {
            let mut bm = bytes::BytesMut::with_capacity(32);
            tx.write_all(b"uhalf-pbuf").await.unwrap();
            while bm.len() < 10 {
                let n = poll_fn(|cx| rx.poll_read_buf(cx, &mut bm)).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&bm[..], b"uhalf-pbuf");

            tx.write_all(b"-rbuf").await.unwrap();
            while bm.len() < 15 {
                let n = rx.read_buf(&mut bm).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(&bm[..], b"uhalf-pbuf-rbuf");
        }

        tx.shutdown().await.unwrap();
        let mut eof_buf = [MaybeUninit::<u8>::uninit(); 8];
        assert!(rx.read_uninit(&mut eof_buf).await.unwrap().is_empty());
    });
}

/// Exercises `read_vec`, `read_uninit`, `AsyncBufRead`, and `write_all_vectored`
/// on a `RecvBuffers`-backed buffered `TcpStream` from outside the crate.
#[test]
fn multishot_buffered_tcp_stream_datapath_apis() {
    LocalExecutorBuilder::new(Placement::Unbound)
        .recv_buffers(RecvBuffers::exact(16, 256))
        .make()
        .unwrap()
        .run(async {
            let (server, mut client) = tcp_pair().await;
            let mut server = server.buffered_with(Preallocated::new(512));

            let header = 2048u32.to_be_bytes();
            let payload: Vec<u8> = (0..2048usize).map(|i| (i % 251) as u8).collect();
            let mut bufs = [IoSlice::new(&header), IoSlice::new(&payload)];
            client.write_all_vectored(&mut bufs).await.unwrap();

            let mut hdr = Vec::with_capacity(4);
            while hdr.len() < 4 {
                let n = server.read_vec(&mut hdr).await.unwrap();
                assert!(n > 0);
            }
            assert_eq!(hdr.as_slice(), &header);

            let mut received = Vec::with_capacity(payload.len());
            while received.len() < 1024 {
                let n = server.read_vec(&mut received).await.unwrap();
                assert!(n > 0);
            }

            while received.len() < payload.len() {
                let avail = server.fill_buf().await.unwrap();
                assert!(!avail.is_empty());
                let take = avail.len().min(payload.len() - received.len());
                received.extend_from_slice(&avail[..take]);
                server.consume(take);
            }
            assert_eq!(received, payload);
        });
}

/// `read_vec(&mut Vec::new())` grows and reads pending bytes rather than
/// returning `Ok(0)` prematurely, returning `Ok(0)` only on EOF (matching
/// `read_buf(&mut Vec::new())` under `feature = "bytes"`).
#[test]
fn read_vec_grows_empty_vec_and_returns_zero_only_on_eof() {
    LocalExecutor::default().run(async {
        let (mut server, mut client) = tcp_pair().await;
        client.write_all(b"pending-bytes").await.unwrap();
        client.close().await.unwrap();

        let mut out = Vec::new();
        assert_eq!(out.capacity(), 0);
        let first = server.read_vec(&mut out).await.unwrap();
        assert!(first > 0, "read_vec on empty Vec must grow and read data");
        while server.read_vec(&mut out).await.unwrap() > 0 {}
        assert_eq!(out, b"pending-bytes");

        #[cfg(feature = "bytes")]
        {
            let (mut server2, mut client2) = tcp_pair().await;
            client2.write_all(b"pending-bytes").await.unwrap();
            client2.close().await.unwrap();

            let mut out2: Vec<u8> = Vec::new();
            let first2 = server2.read_buf(&mut out2).await.unwrap();
            assert!(first2 > 0);
            while server2.read_buf(&mut out2).await.unwrap() > 0 {}
            assert_eq!(out2, b"pending-bytes");
        }
    });
}

/// Verifies `read_buf` and `poll_read_buf` accept `&mut dyn bytes::BufMut`
/// (`T: BufMut + ?Sized`) across `TcpStream`, `TcpReadHalf`, `UnixStream`,
/// and `UnixReadHalf`.
#[cfg(feature = "bytes")]
#[test]
fn read_buf_accepts_dyn_buf_mut_on_all_stream_types() {
    LocalExecutor::default().run(async {
        let (mut server, mut client) = tcp_pair().await;
        client.write_all(b"dyn-tcp-poll").await.unwrap();
        let mut bm = bytes::BytesMut::with_capacity(32);
        while bm.len() < 12 {
            let dyn_buf: &mut dyn bytes::BufMut = &mut bm;
            let n = poll_fn(|cx| server.poll_read_buf(cx, dyn_buf))
                .await
                .unwrap();
            assert!(n > 0);
        }
        assert_eq!(&bm[..], b"dyn-tcp-poll");

        client.write_all(b"-async").await.unwrap();
        while bm.len() < 18 {
            let dyn_buf: &mut dyn bytes::BufMut = &mut bm;
            let n = server.read_buf(dyn_buf).await.unwrap();
            assert!(n > 0);
        }
        assert_eq!(&bm[..], b"dyn-tcp-poll-async");

        let (mut rx, _tx) = server.split();
        client.write_all(b"-half").await.unwrap();
        while bm.len() < 23 {
            let dyn_buf: &mut dyn bytes::BufMut = &mut bm;
            let n = poll_fn(|cx| rx.poll_read_buf(cx, dyn_buf)).await.unwrap();
            assert!(n > 0);
        }
        client.write_all(b"-end").await.unwrap();
        while bm.len() < 27 {
            let dyn_buf: &mut dyn bytes::BufMut = &mut bm;
            let n = rx.read_buf(dyn_buf).await.unwrap();
            assert!(n > 0);
        }
        assert_eq!(&bm[..], b"dyn-tcp-poll-async-half-end");

        let (mut u_tx, mut u_rx) = UnixStream::pair().unwrap();
        let mut ubm = bytes::BytesMut::with_capacity(32);
        u_tx.write_all(b"dyn-unix").await.unwrap();
        while ubm.len() < 8 {
            let dyn_buf: &mut dyn bytes::BufMut = &mut ubm;
            let n = poll_fn(|cx| u_rx.poll_read_buf(cx, dyn_buf)).await.unwrap();
            assert!(n > 0);
        }
        u_tx.write_all(b"-a").await.unwrap();
        while ubm.len() < 10 {
            let dyn_buf: &mut dyn bytes::BufMut = &mut ubm;
            let n = u_rx.read_buf(dyn_buf).await.unwrap();
            assert!(n > 0);
        }
        let (mut urx, _utx) = u_rx.split();
        u_tx.write_all(b"-b").await.unwrap();
        while ubm.len() < 12 {
            let dyn_buf: &mut dyn bytes::BufMut = &mut ubm;
            let n = poll_fn(|cx| urx.poll_read_buf(cx, dyn_buf)).await.unwrap();
            assert!(n > 0);
        }
        u_tx.write_all(b"-c").await.unwrap();
        while ubm.len() < 14 {
            let dyn_buf: &mut dyn bytes::BufMut = &mut ubm;
            let n = urx.read_buf(dyn_buf).await.unwrap();
            assert!(n > 0);
        }
        assert_eq!(&ubm[..], b"dyn-unix-a-b-c");
    });
}

/// All-empty `write_vectored(&[IoSlice::new(&[])])` after
/// `shutdown(Shutdown::Write)` reports `BrokenPipe`, matching scalar
/// `write(&[])`.
#[test]
fn all_empty_write_vectored_after_shutdown_write_returns_broken_pipe() {
    LocalExecutor::default().run(async {
        let (_server, mut client) = tcp_pair().await;
        client.shutdown(Shutdown::Write).await.unwrap();
        let err = client
            .write_vectored(&[IoSlice::new(&[])])
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");

        let (mut tx, _rx) = UnixStream::pair().unwrap();
        tx.shutdown(Shutdown::Write).await.unwrap();
        let err = tx.write_vectored(&[IoSlice::new(&[])]).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
    });
}

/// `read(&mut [])` returns `Ok(0)` immediately without blocking across
/// non-buffered, completion-buffered, and multishot-buffered streams when no
/// data is pending, without losing subsequent data.
#[test]
fn empty_buffer_read_returns_ok_zero_immediately_across_modes() {
    LocalExecutor::default().run(async {
        let (mut server, mut client) = tcp_pair().await;
        let ready = poll_once(server.read(&mut [])).await;
        assert!(matches!(ready, Some(Ok(0))));
        client.write_all(b"nb").await.unwrap();
        let mut out = [0u8; 2];
        server.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"nb");

        let mut buffered = server.buffered_with(Preallocated::new(128));
        let ready = poll_once(buffered.read(&mut [])).await;
        assert!(matches!(ready, Some(Ok(0))));
        client.write_all(b"bf").await.unwrap();
        buffered.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"bf");

        let (mut u_tx, mut u_rx) = UnixStream::pair().unwrap();
        assert!(matches!(poll_once(u_rx.read(&mut [])).await, Some(Ok(0))));
        u_tx.write_all(b"ux").await.unwrap();
        u_rx.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"ux");
    });

    LocalExecutorBuilder::new(Placement::Unbound)
        .recv_buffers(RecvBuffers::exact(8, 128))
        .make()
        .unwrap()
        .run(async {
            let (server, mut client) = tcp_pair().await;
            let mut server = server.buffered_with(Preallocated::new(256));
            let ready = poll_once(server.read(&mut [])).await;
            assert!(matches!(ready, Some(Ok(0))));
            client.write_all(b"ms").await.unwrap();
            let mut out = [0u8; 2];
            server.read_exact(&mut out).await.unwrap();
            assert_eq!(&out, b"ms");
        });
}

/// Guard for `IORING_POLL_ADD_MULTI` with short reads and immediate peer EOF:
/// when a peer writes fewer bytes than the read buffer and immediately shuts
/// down its write half (both synchronously and while the reader is parked on
/// `rx_known_empty`), short reads never set `rx_known_empty` and `ready_gen`
/// clears it on `POLLIN | POLLRDHUP`, so the reader drains the final bytes and
/// then observes `Ok(0)` EOF without hanging.
///
/// Wrapped in a worker thread + external deadline so a hang regression fails
/// promptly instead of stalling the test suite.
#[test]
fn poll_multi_short_read_followed_by_immediate_eof_never_hangs() {
    use std::net::Shutdown;
    use std::time::Duration;

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        LocalExecutor::default().run(async {
            for round in 0..100u32 {
                let (mut server, mut client) = tcp_pair().await;
                let mut buf = vec![0u8; 16 * 1024];
                assert!(poll_once(server.read(&mut buf)).await.is_none());

                client.write_all(b"warm").await.unwrap();
                let n = server.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"warm");

                client.write_all(b"last").await.unwrap();
                client.shutdown(Shutdown::Write).await.unwrap();
                drop(client);

                server
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut got = Vec::new();
                loop {
                    let n = server
                        .read(&mut buf)
                        .await
                        .unwrap_or_else(|e| panic!("TCP round {round}: read failed: {e}"));
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                assert_eq!(got, b"last", "TCP round {round}");

                let (mut u_tx, mut u_rx) = UnixStream::pair().unwrap();
                assert!(poll_once(u_rx.read(&mut buf)).await.is_none());

                u_tx.write_all(b"warm").await.unwrap();
                let n = u_rx.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"warm");

                u_tx.write_all(b"last").await.unwrap();
                u_tx.shutdown(Shutdown::Write).await.unwrap();
                drop(u_tx);

                u_rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                got.clear();
                loop {
                    let n = u_rx
                        .read(&mut buf)
                        .await
                        .unwrap_or_else(|e| panic!("Unix round {round}: read failed: {e}"));
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                assert_eq!(got, b"last", "Unix round {round}");
            }

            {
                use std::io::Write;

                let (mut std_tx, mut u_rx) = unix_pair_std_peer();
                let mut buf = vec![0u8; 4096];
                assert!(poll_once(u_rx.read(&mut buf)).await.is_none());
                glommio::timer::sleep(Duration::from_millis(1)).await;

                let sender = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(10));
                    std_tx.write_all(b"parked-last").unwrap();
                    std_tx.shutdown(Shutdown::Write).unwrap();
                    drop(std_tx);
                });

                u_rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut got = Vec::new();
                loop {
                    let n = u_rx.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                assert_eq!(got, b"parked-last");
                sender.join().unwrap();
            }
        });
        let _ = done_tx.send(());
    });

    done_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("poll_multi_short_read_followed_by_immediate_eof_never_hangs timed out");
    worker.join().unwrap();
}

/// Design guard for `IORING_POLL_ADD_MULTI` over repeated request/reply cycles,
/// `read_timeout` expiration, and clean recovery after timeout.
#[test]
fn poll_multi_ping_pong_timeout_and_recovery() {
    use std::io::ErrorKind;
    use std::time::Duration;

    LocalExecutor::default().run(async {
        let (mut server, mut client) = tcp_pair().await;

        let echo = glommio::spawn_local(async move {
            let mut sbuf = [0u8; 8];
            for _ in 0..100u32 {
                server.read_exact(&mut sbuf).await.unwrap();
                server.write_all(&sbuf).await.unwrap();
            }
            glommio::timer::sleep(Duration::from_millis(60)).await;
            server.write_all(b"after-timeout").await.unwrap();
        });

        let mut cbuf = [0u8; 8];
        for i in 0..100u32 {
            let msg = format!("req-{i:04}");
            client.write_all(msg.as_bytes()).await.unwrap();
            client.read_exact(&mut cbuf).await.unwrap();
            assert_eq!(&cbuf, msg.as_bytes());
        }

        client
            .set_read_timeout(Some(Duration::from_millis(15)))
            .unwrap();
        let mut timeout_buf = [0u8; 16];
        let err = client.read(&mut timeout_buf).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TimedOut);

        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut after = [0u8; 13];
        client.read_exact(&mut after).await.unwrap();
        assert_eq!(&after, b"after-timeout");
        echo.await;
    });
}

/// Cross-API state handoff guard: abandoning a pending `PollMulti` read,
/// peeking, splitting/unsplitting, and upgrading via `buffered_with` after
/// `PollMulti` has genuinely been dispatched in the kernel.
#[test]
fn poll_multi_abandoned_read_peek_split_unsplit_and_buffered_handoff() {
    use std::time::Duration;

    LocalExecutor::default().run(async {
        let (mut server, mut client) = tcp_pair().await;
        let mut buf = [0u8; 64];

        assert!(poll_once(server.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;

        client.write_all(b"hello").await.unwrap();
        let mut pbuf = [0u8; 16];
        let pn = server.peek(&mut pbuf).await.unwrap();
        assert_eq!(&pbuf[..pn], b"hello");

        let (mut rx, tx) = server.split();
        let n = rx.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"hello");

        assert!(poll_once(rx.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;
        let mut server = TcpStream::reunite(rx, tx).expect("reunite split pair");
        client.write_all(b"world").await.unwrap();
        let n = server.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"world");

        assert!(poll_once(server.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;
        let mut buffered = server.buffered_with(Preallocated::new(256));
        client.write_all(b"buffered").await.unwrap();
        let mut out = [0u8; 8];
        buffered.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"buffered");
    });
}

/// Opening more than `ring_depth` (default 128) sockets with dispatched
/// persistent `PollMulti`, dropping 200 mid-wait (400 CQEs > 256-entry CQ ring,
/// exercising CQ overflow), and using the rest must cleanly cancel dropped
/// sources (delivering immediate EOF to every peer of the dropped batch) and
/// never stall or leak `persistent_in_kernel`.
#[test]
fn poll_multi_exceeding_ring_depth_cancels_cleanly_on_drop() {
    use std::io::Read;
    use std::time::Duration;

    let mut dropped_peers = Vec::with_capacity(200);
    let ex = LocalExecutor::default();
    ex.run(async {
        let mut pairs = Vec::with_capacity(260);
        let mut buf = [0u8; 64];
        for _ in 0..260 {
            let (std_tx, mut rx) = unix_pair_std_peer();
            assert!(poll_once(rx.read(&mut buf)).await.is_none());
            pairs.push((std_tx, rx));
        }
        glommio::timer::sleep(Duration::from_millis(1)).await;

        for (peer, rx) in pairs.drain(0..200) {
            drop(rx);
            dropped_peers.push(peer);
        }

        for (i, (mut peer, mut rx)) in pairs.into_iter().enumerate() {
            use std::io::Write;
            let payload = format!("m{i}");
            peer.write_all(payload.as_bytes()).unwrap();
            let n = rx.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], payload.as_bytes());
        }
    });

    for (i, mut peer) in dropped_peers.into_iter().enumerate() {
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 8];
        let n = peer
            .read(&mut buf)
            .unwrap_or_else(|e| panic!("dropped peer {i} did not observe immediate EOF: {e}"));
        assert_eq!(n, 0, "dropped peer {i} expected EOF");
    }
    drop(ex);
}

/// Regression test for short reads that do NOT drain the socket receive queue
/// (`AF_UNIX` `SCM_RIGHTS` control-message boundaries and `TCP` `MSG_OOB`
/// urgent boundaries). Under `PollMulti`, a short read (`0 < n < buf.len()`)
/// must NOT mark the socket empty before `EAGAIN` is actually observed, or the
/// subsequent `poll_once(read)` would park forever waiting for bytes that
/// already arrived.
#[test]
fn poll_multi_short_reads_with_queued_bytes_never_hang() {
    use nix::sys::socket::{send, sendmsg, ControlMessage, MsgFlags};
    use std::os::unix::io::AsRawFd;
    use std::time::Duration;

    LocalExecutor::default().run(async {
        let (mut u_tx, mut u_rx) = UnixStream::pair().unwrap();
        let mut buf = [0u8; 64];
        assert!(poll_once(u_rx.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;

        let (pipe_r, _pipe_w) = nix::unistd::pipe().unwrap();
        let fds = [pipe_r.as_raw_fd()];
        let cmsg = [ControlMessage::ScmRights(&fds)];
        let iov = [IoSlice::new(b"aaa")];
        let sent = sendmsg::<()>(u_tx.as_raw_fd(), &iov, &cmsg, MsgFlags::empty(), None).unwrap();
        assert_eq!(sent, 3);
        u_tx.write_all(b"bbb").await.unwrap();
        glommio::timer::sleep(Duration::from_millis(1)).await;

        let n1 = poll_once(u_rx.read(&mut buf))
            .await
            .expect("first Unix read must resolve immediately")
            .unwrap();
        assert_eq!(&buf[..n1], b"aaa");
        let n2 = poll_once(u_rx.read(&mut buf))
            .await
            .expect("second Unix read after SCM_RIGHTS short read must not park on rx_known_empty")
            .unwrap();
        assert_eq!(&buf[..n2], b"bbb");

        let (mut server, mut client) = tcp_pair().await;
        assert!(poll_once(server.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;

        client.write_all(b"aaa").await.unwrap();
        let oob_sent = send(client.as_raw_fd(), b"X", MsgFlags::MSG_OOB).unwrap();
        assert_eq!(oob_sent, 1);
        client.write_all(b"bbb").await.unwrap();
        glommio::timer::sleep(Duration::from_millis(5)).await;

        let mut got = Vec::new();
        while got.len() < 6 {
            let n = poll_once(server.read(&mut buf))
                .await
                .expect("TCP read with queued bytes after MSG_OOB must resolve immediately")
                .unwrap();
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, b"aaabbb");
    });
}

/// Regression test verifying that:
/// 1. Dropping a stream with a dispatched `PollMulti` right before
///    `LocalExecutor::run` returns flushes its queued `AsyncCancel` on
///    `run()` exit so the peer observes immediate EOF even while `ex` stays
///    alive (and never enters another reactor pass).
/// 2. Migrating a stream via `into_accepted()` synchronously flushes its
///    dispatched `PollMulti` before transferring the raw descriptor to another
///    executor so the peer sees TCP FIN immediately when the migrated stream
///    drops while `ex1` stays alive.
#[test]
fn poll_multi_drop_and_into_accepted_deliver_eof_immediately() {
    if !poll_multi_enabled() {
        return;
    }
    use std::io::{Read, Write};
    use std::time::Duration;

    {
        let ex = LocalExecutor::default();
        let peer = ex.run(async move {
            let (std_tx, mut rx) = unix_pair_std_peer();
            let mut buf = [0u8; 32];
            assert!(poll_once(rx.read(&mut buf)).await.is_none());
            glommio::timer::sleep(Duration::from_millis(1)).await;
            drop(rx);
            std_tx
        });
        let mut peer = peer;
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 8];
        let n = peer
            .read(&mut buf)
            .expect("peer must observe immediate EOF after glommio stream drops");
        assert_eq!(n, 0);
        drop(ex);
    }

    {
        let ex1 = LocalExecutor::default();
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (ping_tx, ping_rx) = std::sync::mpsc::channel();
        let (peer_done_tx, peer_done_rx) = std::sync::mpsc::channel();

        let peer = std::thread::spawn(move || {
            let bind_addr = addr_rx.recv().unwrap();
            let mut client = std::net::TcpStream::connect(bind_addr).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            ping_rx.recv().unwrap();
            client.write_all(b"ping").unwrap();
            let mut resp = [0u8; 4];
            client.read_exact(&mut resp).unwrap();
            assert_eq!(&resp, b"pong");
            let mut eof = [0u8; 8];
            let n = client
                .read(&mut eof)
                .expect("peer must observe immediate TCP FIN after migrated stream drops");
            assert_eq!(n, 0);
            peer_done_tx.send(()).unwrap();
        });

        let accepted = ex1.run(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            let mut stream = listener.accept().await.unwrap();
            let mut buf = [0u8; 32];
            assert!(poll_once(stream.read(&mut buf)).await.is_none());
            glommio::timer::sleep(Duration::from_millis(1)).await;
            stream.into_accepted()
        });
        ping_tx.send(()).unwrap();

        let ex2 = LocalExecutor::default();
        ex2.run(async move {
            let mut stream = accepted.bind_to_executor();
            let mut got = [0u8; 4];
            stream.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"ping");
            stream.write_all(b"pong").await.unwrap();
            drop(stream);
        });

        peer_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("peer did not see TCP FIN while ex1 stayed alive");
        peer.join().unwrap();
        drop(ex2);
        drop(ex1);
    }
}

/// Regression test for transitioning a `Preallocated` buffered stream from a
/// large direct read (`buf.len() >= buffer_size`, which arms `PollMulti`) to a
/// small buffered read (`buf.len() < buffer_size`, which arms `recv_into`) when
/// `RecvBuffers` is disabled. `PollMulti` must be disarmed cleanly so it never
/// remains co-armed alongside `recv_into` or pins `struct file` on drop.
#[test]
fn poll_multi_to_preallocated_recv_into_handoff() {
    use std::io::Read;
    use std::time::Duration;

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (peer_tx, peer_rx) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        use std::io::Write;
        let mut peer: std::os::unix::net::UnixStream = peer_rx.recv().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        ready_rx.recv().unwrap();
        peer.write_all(b"large-read-msg").unwrap();
        ready_rx.recv().unwrap();
        peer.write_all(b"small-msg").unwrap();
        let mut eof = [0u8; 8];
        let n = peer
            .read(&mut eof)
            .expect("peer must see immediate EOF after buffered stream drops");
        assert_eq!(n, 0);
    });

    let ex = LocalExecutorBuilder::new(Placement::Unbound)
        .recv_buffers(RecvBuffers::none())
        .make()
        .unwrap();
    ex.run(async move {
        let (std_tx, rx) = unix_pair_std_peer();
        peer_tx.send(std_tx).unwrap();
        let mut buffered = rx.buffered_with(Preallocated::new(64));

        let mut large = [0u8; 128];
        assert!(poll_once(buffered.read(&mut large)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;
        ready_tx.send(()).unwrap();
        let n = buffered.read(&mut large).await.unwrap();
        assert_eq!(&large[..n], b"large-read-msg");

        let mut small = [0u8; 9];
        assert!(poll_once(buffered.read(&mut small)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;
        ready_tx.send(()).unwrap();
        buffered.read_exact(&mut small).await.unwrap();
        assert_eq!(&small, b"small-msg");
        drop(buffered);
    });

    peer.join().unwrap();
    drop(ex);
}

/// Regression test verifying that under `DEFER_TASKRUN` `PollMulti`, `peek()`,
/// `shutdown(Shutdown::Read)`, and already-arrived data racing an expired
/// `read_timeout` all clear or bypass stale `rx_known_empty` state.
#[test]
fn poll_multi_peek_shutdown_and_expired_timeout_with_ready_data() {
    if !poll_multi_enabled() {
        return;
    }
    use std::io::Write;
    use std::time::Duration;

    LocalExecutor::default().run(async {
        let (mut u_tx, mut u_rx) = UnixStream::pair().unwrap();
        let mut buf = [0u8; 32];
        assert!(poll_once(u_rx.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;

        u_tx.write_all(b"peeked").await.unwrap();
        let mut pbuf = [0u8; 16];
        let pn = u_rx.peek(&mut pbuf).await.unwrap();
        assert_eq!(&pbuf[..pn], b"peeked");
        let immediate = poll_once(u_rx.read(&mut buf))
            .await
            .expect("read immediately after peek must not park on stale rx_known_empty")
            .unwrap();
        assert_eq!(&buf[..immediate], b"peeked");

        assert!(poll_once(u_rx.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;
        u_rx.shutdown(Shutdown::Read).await.unwrap();
        let eof = poll_once(u_rx.read(&mut buf))
            .await
            .expect("read immediately after shutdown(Read) must observe EOF")
            .unwrap();
        assert_eq!(eof, 0);

        let (mut std_tx, mut rx) = unix_pair_std_peer();
        assert!(poll_once(rx.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;

        rx.set_read_timeout(Some(Duration::from_millis(15)))
            .unwrap();
        assert!(poll_once(rx.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(30)).await;
        std_tx.write_all(b"on-time").unwrap();

        let n = poll_once(rx.read(&mut buf))
            .await
            .expect("read with ready data must resolve immediately")
            .expect("ready data in socket must win over expired read_timeout");
        assert_eq!(&buf[..n], b"on-time");
    });
}

/// Regression test (T2): dropping the split read half while `PollMulti` is
/// dispatched and the write half stays alive must cancel `PollMulti` cleanly
/// without closing the shared socket; once the write half drops, the peer must
/// observe immediate EOF while the executor remains alive.
#[test]
fn poll_multi_split_rx_drop_while_tx_lives_delivers_eof_when_tx_drops() {
    use std::io::Read;
    use std::time::Duration;

    let ex = LocalExecutor::default();
    let mut peer = ex.run(async {
        let (peer, stream) = unix_pair_std_peer();
        let (mut rx, mut tx) = stream.split();
        let mut buf = [0u8; 16];
        assert!(poll_once(rx.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;

        // Drop rx while tx still owns the shared Rc<UnixStream>.
        drop(rx);
        tx.write_all(b"still-open").await.unwrap();
        drop(tx);
        peer
    });

    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut got = [0u8; 10];
    peer.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"still-open");
    let mut eof = [0u8; 8];
    assert_eq!(
        peer.read(&mut eof)
            .expect("peer must see immediate EOF after tx half drops"),
        0
    );
    drop(ex);
}

/// Regression test (T2): extracting a `TcpStream` descriptor via `into_raw_fd()`
/// while `PollMulti` is dispatched and re-wrapping it on the same executor must
/// cancel the old `PollMulti`, receive subsequent bytes cleanly, and deliver
/// immediate FIN on drop.
#[test]
fn poll_multi_into_raw_fd_rewrap_same_executor() {
    use std::io::{Read, Write};
    use std::os::unix::io::{FromRawFd, IntoRawFd};
    use std::time::Duration;

    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let addr = addr_rx.recv().unwrap();
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        go_rx.recv().unwrap();
        client.write_all(b"rewrapped").unwrap();
        let mut eof = [0u8; 8];
        let n = client
            .read(&mut eof)
            .expect("peer must see immediate TCP FIN after rewrapped stream drops");
        assert_eq!(n, 0);
    });

    let ex = LocalExecutor::default();
    ex.run(async move {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        addr_tx.send(listener.local_addr().unwrap()).unwrap();
        let mut stream = listener.accept().await.unwrap();
        let mut buf = [0u8; 32];
        assert!(poll_once(stream.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;

        let raw_fd = stream.into_raw_fd();
        // SAFETY: `into_raw_fd()` disarmed and flushed Glommio state while
        // transferring unique ownership of the still-open TCP descriptor.
        let mut rewrapped = unsafe { TcpStream::from_raw_fd(raw_fd) };
        go_tx.send(()).unwrap();
        let mut got = [0u8; 9];
        rewrapped.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"rewrapped");
        drop(rewrapped);
    });
    peer.join().unwrap();
    drop(ex);
}

/// Regression test (T2): exercises `PollMulti` on an executor with eager
/// `RecvBuffers` (provided-buffer `DEFER_TASKRUN` socket ring) across
/// non-buffered reads, buffered upgrade (`RecvMulti`), and immediate EOF on
/// drop.
#[test]
fn poll_multi_with_eager_recv_buffers_nonbuffered_and_buffered_handoff() {
    use std::io::{Read, Write};
    use std::time::Duration;

    let ex = LocalExecutorBuilder::new(Placement::Unbound)
        .recv_buffers(RecvBuffers::exact(64, 4096))
        .make()
        .unwrap();
    let mut peer = ex.run(async {
        let (mut peer, mut rx) = unix_pair_std_peer();
        let mut buf = [0u8; 32];
        assert!(poll_once(rx.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;

        peer.write_all(b"eager-poll").unwrap();
        let n = rx.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"eager-poll");

        // Re-park PollMulti, then upgrade to buffered (RecvMulti) and read.
        assert!(poll_once(rx.read(&mut buf)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;
        let mut buffered = rx.buffered_with(Preallocated::new(256));
        peer.write_all(b"eager-recv").unwrap();
        let mut out = [0u8; 10];
        buffered.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"eager-recv");

        // Park RecvMulti and drop while armed; peer must see immediate EOF.
        assert!(poll_once(buffered.read(&mut out)).await.is_none());
        glommio::timer::sleep(Duration::from_millis(1)).await;
        drop(buffered);
        peer
    });

    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut eof = [0u8; 8];
    assert_eq!(
        peer.read(&mut eof)
            .expect("peer must see immediate EOF after eager RecvMulti drop"),
        0
    );
    drop(ex);
}

/// Regression test (Round 2 Choice A2): dropping a stream with an armed
/// `PollMulti` right before `LocalExecutor::run` exits — including on a panic
/// unwind — flushes queued cancellations on `run()` exit so a peer waiting for
/// EOF never deadlocks while the `LocalExecutor` remains alive.
#[test]
fn poll_multi_drop_at_run_exit_and_panic_unwind_deliver_eof_while_executor_lives() {
    use std::io::Read;
    use std::time::Duration;

    // Unwind path: stream dropped during panic unwind inside `ex.run(...)`.
    let ex = LocalExecutor::default();
    let (peer_tx, peer_rx) = std::sync::mpsc::channel();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ex.run(async move {
            let (std_tx, mut rx) = unix_pair_std_peer();
            peer_tx.send(std_tx).unwrap();
            let mut buf = [0u8; 16];
            assert!(poll_once(rx.read(&mut buf)).await.is_none());
            glommio::timer::sleep(Duration::from_millis(1)).await;
            panic!("unwind with armed PollMulti still in scope");
        });
    }));
    assert!(res.is_err());

    let mut peer = peer_rx.recv().unwrap();
    peer.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut buf = [0u8; 8];
    let n = peer
        .read(&mut buf)
        .expect("peer must observe immediate EOF after panic unwind inside ex.run while ex lives");
    assert_eq!(n, 0);
    drop(ex);
}
