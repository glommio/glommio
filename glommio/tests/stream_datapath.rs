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
