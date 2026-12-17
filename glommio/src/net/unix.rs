//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use super::{datagram::GlommioDatagram, stream::GlommioStream, ImmediateAccepts};
use crate::{
    net::stream::{Buffered, NonBuffered, Preallocated, RxBuf},
    reactor::Reactor,
};
use futures_lite::{
    future::poll_fn,
    io::{AsyncBufRead, AsyncRead, AsyncWrite},
    ready,
    stream::{self, Stream},
};
use nix::sys::socket::UnixAddr;
use pin_project_lite::pin_project;
use socket2::{Domain, Socket, Type};
use std::{
    io::{self, IoSlice},
    mem::{ManuallyDrop, MaybeUninit},
    net::Shutdown,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            io::{AsRawFd, FromRawFd, RawFd},
            net::{self, SocketAddr},
        },
    },
    path::Path,
    pin::Pin,
    rc::{Rc, Weak},
    task::{Context, Poll},
    time::Duration,
};

use crate::Result;

/// The address a Unix socket binds to, refusing a path that holds a NUL
/// anywhere but first, as a file path holding one is refused. The kernel ends
/// such a path at its first NUL, so it would bind a different file. A leading
/// NUL names a Linux abstract address instead, whose name is as long as the
/// address says and may hold any byte.
fn bind_address(path: &Path) -> io::Result<socket2::SockAddr> {
    match path.as_os_str().as_bytes() {
        [0, ..] => {}
        _ => drop(crate::sys::source::NativePath::try_from(path)?),
    }
    socket2::SockAddr::unix(path)
}

#[derive(Debug)]
/// A Unix socket server, listening for connections.
///
/// After creating a UnixListener by binding it to a socket address, it listens
/// for incoming Unix connections. These can be accepted by calling [`accept`]
/// or [`shared_accept`], or by iterating over the Incoming iterator returned by
/// [`incoming`].
///
/// A good networking architecture within a thread-per-core model needs to take
/// into account parallelism and spawn work into multiple executors. If
/// everything happens inside the same Executor, then at most one thread is
/// used. Sometimes this is what you want: you may want to dedicate a CPU
/// entirely for networking, or even use specialized ports for each CPU of the
/// application, but most likely it isn't.
///
/// There are so far only one approach to load balancing possible with the
/// `UnixListener`:
///
/// * It is possible to use [`shared_accept`] instead of [`accept`]: that
///   returns an object that implements [`Send`]. You can then use a
///   [`shared_channel`] to send the accepted connection into multiple
///   executors. The object returned by [`shared_accept`] can then be bound to
///   its executor with [`bind_to_executor`], at which point it becomes a
///   standard [`UnixStream`].
///
///
/// The socket will be closed when the value is dropped.
///
/// [`accept`]: UnixListener::accept
/// [`shared_accept`]: UnixListener::shared_accept
/// [`bind`]: UnixListener::bind
/// [`incoming`]: UnixListener::incoming
/// [`bind_to_executor`]: AcceptedUnixStream::bind_to_executor
/// [`Send`]: https://doc.rust-lang.org/std/marker/trait.Send.html
/// [`shared_channel`]: ../channels/shared_channel/index.html
pub struct UnixListener {
    reactor: Weak<Reactor>,
    listener: net::UnixListener,
    immediate: ImmediateAccepts,
}

impl AsRawFd for UnixListener {
    fn as_raw_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }
}

impl AsFd for UnixListener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }
}

impl UnixListener {
    /// Creates a Unix listener bound to the specified path.
    ///
    /// The path must not already exist: binding fails if a file, including a
    /// socket left behind by an earlier listener, is already there. A Unix
    /// socket cannot be shared between listeners the way a TCP port bound
    /// with `SO_REUSEPORT` can, so to spread connections over several
    /// executors, accept them with [`shared_accept`] and send them on.
    ///
    /// A path holding a NUL is refused with [`std::io::ErrorKind::InvalidInput`],
    /// unless the NUL comes first: a path starting with a NUL binds a Linux
    /// abstract address, and an empty path binds an abstract address the
    /// kernel picks. glommio's `connect` and `send_to` take only file paths,
    /// so they cannot reach an abstract address.
    ///
    /// [`shared_accept`]: UnixListener::shared_accept
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let _listener = UnixListener::bind("/tmp/named").unwrap();
    /// });
    /// ```
    pub fn bind<A: AsRef<Path>>(addr: A) -> Result<UnixListener> {
        let addr = bind_address(addr.as_ref())?;
        let sk = Socket::new(Domain::UNIX, Type::STREAM, None)?;

        // See `TcpListener::bind`: `yolo_accept` requires this.
        sk.set_nonblocking(true)?;
        sk.bind(&addr)?;
        sk.listen(128)?;
        let listener = sk.into();

        Ok(UnixListener {
            reactor: Rc::downgrade(&crate::executor().reactor()),
            listener,
            immediate: Default::default(),
        })
    }

    /// Accepts a new incoming Unix connection and allows the result to be sent
    /// to a foreign executor
    ///
    /// This is similar to [`accept`], except it returns an
    /// [`AcceptedUnixStream`] instead of a [`UnixStream`].
    /// [`AcceptedUnixStream`] implements [`Send`], so it can be safely sent
    /// for processing over a shared channel to a different executor.
    ///
    /// This is how to balance connections across multiple executors: unlike
    /// [`TcpListener`], a Unix listener cannot be bound by every executor and
    /// balanced by the OS through `SO_REUSEPORT`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = UnixListener::bind("/tmp/named").unwrap();
    ///     let _stream = listener.shared_accept().await.unwrap();
    /// });
    /// ```
    ///
    /// [`accept`]: UnixListener::accept
    /// [`AcceptedUnixStream`]: struct.AcceptedUnixStream.html
    /// [`UnixStream`]: struct.UnixStream.html
    /// [`Send`]: https://doc.rust-lang.org/std/marker/trait.Send.html
    /// [`TcpListener`]: crate::net::TcpListener
    pub async fn shared_accept(&self) -> Result<AcceptedUnixStream> {
        let reactor = self.reactor.upgrade().unwrap();
        if let Some(fd) = self.immediate.accept(&reactor, self.listener.as_fd()) {
            return Ok(AcceptedUnixStream { fd: fd? });
        }
        let source = reactor.accept(self.listener.as_raw_fd());
        let fd = source.collect_fd().await?;
        Ok(AcceptedUnixStream { fd: fd as RawFd })
    }

    /// Accepts a new incoming Unix connection in this executor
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
    /// use glommio::{net::UnixListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = UnixListener::bind("/tmp/named").unwrap();
    ///     let _stream = listener.accept().await.unwrap();
    /// });
    /// ```
    ///
    /// [`shared_accept`]: UnixListener::accept
    /// [`bind_to_executor`]: AcceptedUnixStream::bind_to_executor
    pub async fn accept(&self) -> Result<UnixStream> {
        let a = self.shared_accept().await?;
        Ok(a.bind_to_executor())
    }

    /// Creates a stream of incoming connections
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use futures_lite::stream::StreamExt;
    /// use glommio::{net::UnixListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = UnixListener::bind("/tmp/named").unwrap();
    ///     let mut incoming = listener.incoming();
    ///     while let Some(conn) = incoming.next().await {
    ///         // handle
    ///     }
    /// });
    /// ```
    pub fn incoming(&self) -> impl Stream<Item = Result<UnixStream>> + Unpin + '_ {
        Box::pin(stream::unfold(self, |listener| async move {
            let res = listener.accept().await;
            Some((res, listener))
        }))
    }

    /// Returns the socket address of the local half of this Unix connection.
    ///
    /// # Examples
    /// ```no_run
    /// use glommio::{net::UnixListener, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = UnixListener::bind("/tmp/named").unwrap();
    ///     println!("Listening on {:?}", listener.local_addr().unwrap());
    /// });
    /// ```
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.listener.local_addr().map_err(Into::into)
    }
}

#[derive(Copy, Clone, Debug)]
/// An Accepted Unix connection that can be moved to a different executor
///
/// A Unix listener has no OS load balancing to fall back on, so this is how
/// its connections reach other executors. The user can accept the connection
/// in one executor through [`shared_accept`] which returns an
/// AcceptedUnixStream.
///
/// Once the `AcceptedUnixStream` arrives at its destination it can then be made
/// active with [`bind_to_executor`]
///
/// # Bind it exactly once
///
/// This type is `Copy` over a raw file descriptor and does not own it.
/// Nothing closes the descriptor until [`bind_to_executor`] turns it into a
/// [`UnixStream`], which closes it when dropped, so bind each accepted stream
/// exactly once. Binding two copies closes the descriptor twice, and the
/// second close can hit an unrelated file or socket that has since been given
/// the same number. Dropping one without binding it leaks the descriptor.
/// Sending it to another executor leaves a copy behind, which must not be
/// bound or used afterwards.
///
/// This is slated to change in 0.13, when the type will own its descriptor
/// and stop being `Copy`.
///
/// [`shared_accept`]: UnixListener::shared_accept
/// [`bind_to_executor`]: AcceptedUnixStream::bind_to_executor
pub struct AcceptedUnixStream {
    fd: RawFd,
}

impl AcceptedUnixStream {
    /// Returns the socket address of the remote peer
    ///
    /// A peer that connected without binding first, which is the usual case,
    /// has an unnamed address.
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        let stream = ManuallyDrop::new(unsafe { net::UnixStream::from_raw_fd(self.fd) });
        stream.peer_addr().map_err(Into::into)
    }

    /// Binds this `AcceptedUnixStream` to the current executor
    ///
    /// This returns a [`UnixStream`] that can then be used normally
    ///
    /// # Examples
    /// ```no_run
    /// use glommio::{
    ///     channels::shared_channel,
    ///     net::UnixListener,
    ///     LocalExecutor,
    ///     LocalExecutorBuilder,
    /// };
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (sender, receiver) = shared_channel::new_bounded(1);
    ///     let sender = sender.connect().await;
    ///
    ///     let listener = UnixListener::bind("/tmp/named").unwrap();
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
    pub fn bind_to_executor(self) -> UnixStream {
        let stream = unsafe { GlommioStream::from_raw_fd(self.fd as _) };
        UnixStream { stream }
    }
}

pin_project! {
    #[derive(Debug)]
    /// A Unix Stream of bytes. This can be used with [`AsyncRead`], [`AsyncBufRead`] and
    /// [`AsyncWrite`]
    ///
    /// [`AsyncRead`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncRead.html
    /// [`AsyncBufRead`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncBufRead.html
    /// [`AsyncWrite`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncWrite.html
    pub struct UnixStream<B: RxBuf = NonBuffered> {
        stream: GlommioStream<net::UnixStream, B>
    }
}

impl FromRawFd for UnixStream {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
        UnixStream {
            stream: GlommioStream::from_raw_fd(fd as _),
        }
    }
}

impl<B: RxBuf> AsRawFd for UnixStream<B> {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.stream().as_raw_fd()
    }
}

impl<B: RxBuf> AsFd for UnixStream<B> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.stream().as_fd()
    }
}

impl UnixStream {
    /// Creates an unnamed pair of connected Unix stream sockets.
    ///
    /// # Examples
    ///
    /// ```
    /// use futures_lite::io::{AsyncReadExt, AsyncWriteExt};
    /// use glommio::{net::UnixStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (mut p1, mut p2) = UnixStream::pair().unwrap();
    ///     let sz = p1.write(&[65u8; 1]).await.unwrap();
    ///     let mut buf = [0u8; 1];
    ///     let sz = p2.read(&mut buf).await.unwrap();
    /// })
    /// ```
    pub fn pair() -> Result<(UnixStream, UnixStream)> {
        let (stream1, stream2) = net::UnixStream::pair()?;
        let stream1 = GlommioStream::from(socket2::Socket::from(stream1));
        let stream2 = GlommioStream::from(socket2::Socket::from(stream2));
        let stream1 = Self { stream: stream1 };
        let stream2 = Self { stream: stream2 };
        Ok((stream1, stream2))
    }

    /// Creates a Unix connection to the specified endpoint.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     UnixStream::connect("/tmp/named").await.unwrap();
    /// })
    /// ```
    pub async fn connect<A: AsRef<Path>>(addr: A) -> Result<UnixStream> {
        let reactor = crate::executor().reactor();

        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        let addr = UnixAddr::new(addr.as_ref()).map_err(io::Error::from)?;
        let source = reactor.connect_owned(OwnedFd::from(socket), addr);
        source.collect_rw().await?;
        let socket = Socket::from(source.take_connect_fd());

        Ok(Self {
            stream: GlommioStream::from(socket),
        })
    }

    /// Creates a buffered Unix connection with default receive buffer.
    pub fn buffered(self) -> UnixStream<Preallocated> {
        self.buffered_with(Preallocated::default())
    }

    /// Creates a buffered Unix connection with custom receive buffer.
    pub fn buffered_with<B: Buffered>(self, buf: B) -> UnixStream<B> {
        UnixStream {
            stream: self.stream.buffered_with(buf),
        }
    }

    /// Wraps a standard library Unix stream without raw-fd `unsafe` for
    /// crate-internal tests.
    #[cfg(test)]
    pub(crate) fn from_std(stream: net::UnixStream) -> Self {
        Self {
            stream: GlommioStream::from(Socket::from(stream)),
        }
    }
}

impl<B: RxBuf> UnixStream<B> {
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
    /// ```
    /// # use glommio::{net::UnixStream, LocalExecutor};
    /// # use std::time::Duration;
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let (stream, _peer) = UnixStream::pair().unwrap();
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
    /// ```
    /// # use glommio::{net::UnixStream, LocalExecutor};
    /// # use std::time::Duration;
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let (stream, _peer) = UnixStream::pair().unwrap();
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
    /// ```
    /// use glommio::{net::UnixStream, LocalExecutor};
    /// use std::io::IoSlice;
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (mut tx, _rx) = UnixStream::pair().unwrap();
    ///     let header = 5u32.to_be_bytes();
    ///     let body = b"hello";
    ///     let mut bufs = [IoSlice::new(&header), IoSlice::new(body)];
    ///     tx.write_all_vectored(&mut bufs).await.unwrap();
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
    /// [`shutdown`]: UnixStream::shutdown
    pub fn poll_shutdown(&self, cx: &mut Context<'_>, how: Shutdown) -> Poll<Result<()>> {
        match ready!(self.stream.poll_shutdown(cx, how)) {
            Ok(()) => Poll::Ready(Ok(())),
            Err(err) => Poll::Ready(Err(err.into())),
        }
    }

    /// Receives data on the socket from the remote address to which it is
    /// connected, without removing that data from the queue.
    ///
    /// On success, returns the number of bytes peeked.
    /// Successive calls return the same data. This is accomplished by passing
    /// MSG_PEEK as a flag to the underlying recv system call.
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
    /// This is an inherent method on `UnixStream` (not part of [`AsyncRead`]).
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
    /// use futures_lite::io::AsyncWriteExt;
    /// use glommio::{net::UnixStream, LocalExecutor};
    /// use std::mem::MaybeUninit;
    ///
    /// LocalExecutor::default().run(async {
    ///     let (mut tx, mut rx) = UnixStream::pair().unwrap();
    ///     tx.write_all(b"hello").await.unwrap();
    ///
    ///     let mut buf = [MaybeUninit::uninit(); 16];
    ///     let got = rx.read_uninit(&mut buf).await.unwrap();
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
    /// This is an inherent method on `UnixStream` (not part of [`AsyncRead`]).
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
    /// This is an inherent method on `UnixStream` (not part of [`AsyncRead`]).
    /// If `buf` has no spare capacity (`buf.len() == buf.capacity()`), reserves
    /// room for at least 64 additional bytes before reading so that `Ok(0)`
    /// unconditionally means end of stream. Pre-reserving capacity with
    /// [`Vec::reserve`] avoids reallocation on the hot path.
    ///
    /// # Examples
    ///
    /// ```
    /// use futures_lite::io::AsyncWriteExt;
    /// use glommio::{net::UnixStream, LocalExecutor};
    ///
    /// LocalExecutor::default().run(async {
    ///     let (mut tx, mut rx) = UnixStream::pair().unwrap();
    ///     tx.write_all(b"hello").await.unwrap();
    ///     tx.close().await.unwrap();
    ///
    ///     let mut out = Vec::new();
    ///     while rx.read_vec(&mut out).await.unwrap() > 0 {}
    ///     assert_eq!(out, b"hello");
    /// });
    /// ```
    pub async fn read_vec(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        poll_fn(|cx| self.poll_read_vec(cx, buf)).await
    }

    /// Polls for reading bytes directly into `buf`'s next uninitialized
    /// writable chunk, advancing `buf` on completion.
    ///
    /// This is an inherent method on `UnixStream` (not part of [`AsyncRead`]).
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
    /// This is an inherent method on `UnixStream` (not part of [`AsyncRead`]).
    /// Returns `Ok(0)` immediately when `buf` has no remaining writable
    /// capacity (or at end of stream).
    ///
    /// # Examples
    ///
    /// ```
    /// use bytes::BytesMut;
    /// use futures_lite::io::AsyncWriteExt;
    /// use glommio::{net::UnixStream, LocalExecutor};
    ///
    /// LocalExecutor::default().run(async {
    ///     let (mut tx, mut rx) = UnixStream::pair().unwrap();
    ///     tx.write_all(b"hello").await.unwrap();
    ///     tx.close().await.unwrap();
    ///
    ///     let mut out = BytesMut::new();
    ///     while rx.read_buf(&mut out).await.unwrap() > 0 {}
    ///     assert_eq!(&out[..], b"hello");
    /// });
    /// ```
    #[cfg(feature = "bytes")]
    pub async fn read_buf<T: bytes::BufMut + ?Sized>(&mut self, buf: &mut T) -> io::Result<usize> {
        poll_fn(|cx| self.poll_read_buf(cx, buf)).await
    }

    /// Returns the socket address of the remote peer of this Unix connection.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let stream = UnixStream::connect("/tmp/named").await.unwrap();
    ///     println!("My peer: {:?}", stream.peer_addr());
    /// })
    /// ```
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        self.stream.stream().peer_addr().map_err(Into::into)
    }

    /// Returns the socket address of the local half of this Unix connection.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixStream, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let stream = UnixStream::connect("/tmp/named").await.unwrap();
    ///     println!("My peer: {:?}", stream.local_addr());
    /// })
    /// ```
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.stream.stream().local_addr().map_err(Into::into)
    }
}

impl<B: RxBuf> UnixStream<B> {
    /// Splits the stream into a read half and a write half that share the
    /// socket, so one task can read while another writes. See
    /// [`TcpStream::split`](crate::net::TcpStream::split).
    pub fn split(self) -> (UnixReadHalf<B>, UnixWriteHalf) {
        let (rx, tx) = self.stream.split();
        (UnixReadHalf { stream: rx }, UnixWriteHalf { stream: tx })
    }

    /// Puts the two halves of a [`split`](Self::split) stream back together.
    ///
    /// Fails, returning both halves, if they come from different streams.
    #[allow(
        clippy::result_large_err,
        reason = "the halves go back to the caller, who still owns the socket through them"
    )]
    pub fn reunite(
        rx: UnixReadHalf<B>,
        tx: UnixWriteHalf,
    ) -> std::result::Result<Self, (UnixReadHalf<B>, UnixWriteHalf)> {
        match GlommioStream::unsplit(rx.stream, tx.stream) {
            Ok(stream) => Ok(Self { stream }),
            Err((rx, tx)) => Err((UnixReadHalf { stream: rx }, UnixWriteHalf { stream: tx })),
        }
    }
}

pin_project! {
    #[derive(Debug)]
    /// The reading half of a [`UnixStream`], from [`UnixStream::split`].
    ///
    /// Implements [`AsyncRead`], and [`AsyncBufRead`] when the stream was
    /// buffered. `peek` lives here.
    ///
    /// [`AsyncRead`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncRead.html
    /// [`AsyncBufRead`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncBufRead.html
    pub struct UnixReadHalf<B: RxBuf = NonBuffered> {
        stream: GlommioStream<Rc<net::UnixStream>, B>
    }
}

pin_project! {
    #[derive(Debug)]
    /// The writing half of a [`UnixStream`], from [`UnixStream::split`].
    ///
    /// Implements [`AsyncWrite`]. `shutdown` lives here.
    ///
    /// [`AsyncWrite`]: https://docs.rs/futures-io/0.3.8/futures_io/trait.AsyncWrite.html
    pub struct UnixWriteHalf {
        stream: GlommioStream<Rc<net::UnixStream>, NonBuffered>
    }
}

impl<B: RxBuf> AsRawFd for UnixReadHalf<B> {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.stream().as_raw_fd()
    }
}

impl<B: RxBuf> AsFd for UnixReadHalf<B> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.stream().as_fd()
    }
}

impl AsRawFd for UnixWriteHalf {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.stream().as_raw_fd()
    }
}

impl AsFd for UnixWriteHalf {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.stream().as_fd()
    }
}

impl<B: RxBuf> UnixReadHalf<B> {
    /// Sets the read timeout, as [`UnixStream::set_read_timeout`] does.
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> Result<()> {
        self.stream.set_read_timeout(dur)
    }

    /// Returns the read timeout.
    pub fn read_timeout(&self) -> Option<Duration> {
        self.stream.read_timeout()
    }

    /// Receives data without removing it from the queue, as
    /// [`UnixStream::peek`] does.
    pub async fn peek(&self, buf: &mut [u8]) -> Result<usize> {
        self.stream.peek(buf).await.map_err(Into::into)
    }

    /// Polls for reading bytes directly into an uninitialized slice, as
    /// [`UnixStream::poll_read_uninit`] does.
    pub fn poll_read_uninit(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        self.stream.poll_read_uninit(cx, buf)
    }

    /// Reads bytes directly into an uninitialized slice, as
    /// [`UnixStream::read_uninit`] does. This is an inherent method (not part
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
    /// means end of stream), as [`UnixStream::poll_read_vec`] does. This is an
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
    /// [`UnixStream::read_vec`] does. This is an inherent method (not part of
    /// [`AsyncRead`]).
    pub async fn read_vec(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        poll_fn(|cx| self.poll_read_vec(cx, buf)).await
    }

    /// Polls for reading bytes directly into `buf`'s next writable chunk, as
    /// [`UnixStream::poll_read_buf`] does. This is an inherent method (not part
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
    /// [`UnixStream::read_buf`] does. This is an inherent method (not part of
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

impl UnixWriteHalf {
    /// Sets the write timeout, as [`UnixStream::set_write_timeout`] does.
    pub fn set_write_timeout(&self, dur: Option<Duration>) -> Result<()> {
        self.stream.set_write_timeout(dur)
    }

    /// Returns the write timeout.
    pub fn write_timeout(&self) -> Option<Duration> {
        self.stream.write_timeout()
    }

    /// Writes every slice in `bufs` in order, as
    /// [`UnixStream::write_all_vectored`] does.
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
    /// [`UnixStream::shutdown`] on the reunited stream takes a [`Shutdown`].
    pub async fn shutdown(&self) -> Result<()> {
        poll_fn(|cx| self.stream.poll_shutdown(cx, Shutdown::Write))
            .await
            .map_err(Into::into)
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

impl<B: Buffered + Unpin> AsyncBufRead for UnixReadHalf<B> {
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

impl<B: RxBuf + Unpin> AsyncRead for UnixReadHalf<B> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for UnixWriteHalf {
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

impl<B: Buffered + Unpin> AsyncBufRead for UnixStream<B> {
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

impl<B: RxBuf + Unpin> AsyncRead for UnixStream<B> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<B: RxBuf + Unpin> AsyncWrite for UnixStream<B> {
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

#[derive(Debug)]
/// A Unix Datagram Socket.
pub struct UnixDatagram {
    socket: GlommioDatagram<net::UnixDatagram>,
}

impl AsRawFd for UnixDatagram {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}

impl AsFd for UnixDatagram {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.socket.as_fd()
    }
}

impl UnixDatagram {
    /// Creates an unnamed pair of connected Unix Datagram sockets.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{net::UnixDatagram, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let (mut p1, mut p2) = UnixDatagram::pair().unwrap();
    ///     let sz = p1.send(&[65u8; 1]).await.unwrap();
    ///     let mut buf = [0u8; 1];
    ///     let sz = p2.recv(&mut buf).await.unwrap();
    /// })
    /// ```
    pub fn pair() -> Result<(UnixDatagram, UnixDatagram)> {
        let (socket1, socket2) = net::UnixDatagram::pair()?;
        let socket1 = GlommioDatagram::from(socket2::Socket::from(socket1));
        let socket2 = GlommioDatagram::from(socket2::Socket::from(socket2));
        let socket1 = Self { socket: socket1 };
        let socket2 = Self { socket: socket2 };
        Ok((socket1, socket2))
    }

    /// Creates a Unix Datagram socket bound to the specified address.
    ///
    /// A path holding a NUL is refused with [`std::io::ErrorKind::InvalidInput`],
    /// unless the NUL comes first: a path starting with a NUL binds a Linux
    /// abstract address, and an empty path binds an abstract address the
    /// kernel picks. glommio's `connect` and `send_to` take only file paths,
    /// so they cannot reach an abstract address.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixDatagram, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let listener = UnixDatagram::bind("/tmp/named_dgram").unwrap();
    ///     println!("Listening on {:?}", listener.local_addr().unwrap());
    /// });
    /// ```
    pub fn bind<A: AsRef<Path>>(addr: A) -> Result<UnixDatagram> {
        let addr = bind_address(addr.as_ref())?;
        let sk = Socket::new(Domain::UNIX, Type::DGRAM, None)?;
        sk.bind(&addr)?;
        Ok(Self {
            socket: GlommioDatagram::from(sk),
        })
    }

    /// Creates a Unix Datagram socket which is not bound to any address.
    pub fn unbound() -> Result<UnixDatagram> {
        let sk = Socket::new(Domain::UNIX, Type::DGRAM, None)?;
        Ok(Self {
            socket: GlommioDatagram::from(sk),
        })
    }

    /// Connects an unbound Unix Datagram socket to the socket bound at the
    /// path `addr`, allowing the [`send`] and [`recv`] methods to be used to
    /// send data and also applies filters to only receive data from that
    /// address.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixDatagram, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UnixDatagram::bind("/tmp/dgram").unwrap();
    ///     let sender = UnixDatagram::unbound().unwrap();
    ///     sender.connect("/tmp/dgram").await.unwrap();
    /// });
    /// ```
    ///
    /// [`send`]: UnixDatagram::send
    /// [`recv`]: UnixDatagram::recv
    pub async fn connect<A: AsRef<Path>>(&self, addr: A) -> Result<()> {
        let addr = UnixAddr::new(addr.as_ref()).map_err(io::Error::from)?;

        let reactor = self.socket.reactor.upgrade().unwrap();
        let source = reactor.connect(self.socket.as_raw_fd(), addr);
        source.collect_rw().await.map(|_| {}).map_err(Into::into)
    }

    /// Stores a receive buffer size that nothing reads.
    ///
    /// Every receive is sized by the buffer handed to it: [`recv`],
    /// [`recv_from`], [`peek`] and [`peek_from`] read at most `buf.len()`
    /// bytes, whatever was set here. Size that buffer instead.
    ///
    /// [`recv`]: UnixDatagram::recv
    /// [`recv_from`]: UnixDatagram::recv_from
    /// [`peek`]: UnixDatagram::peek
    /// [`peek_from`]: UnixDatagram::peek_from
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
    /// [`set_buffer_size`]: UnixDatagram::set_buffer_size
    #[deprecated(
        since = "0.12.1",
        note = "has no effect: receives are sized by the buffer passed to recv, recv_from, peek \
                and peek_from"
    )]
    pub fn buffer_size(&mut self) -> usize {
        self.socket.rx_buf_size
    }

    /// Receives single datagram on the socket, without removing the message
    /// from input queue. On success, returns the number of bytes peeked.
    ///
    /// The function must be called with valid byte array buf of sufficient size
    /// to hold the message bytes. If a message is too long to fit in the
    /// supplied buffer, excess bytes may be discarded.
    ///
    /// As with [`recv`](UnixDatagram::recv), the socket need not be connected:
    /// once [`connect`] has been called only datagrams from that peer arrive,
    /// and before that the next datagram from any sender is peeked.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixDatagram, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UnixDatagram::bind("/tmp/dgram").unwrap();
    ///     let sender = UnixDatagram::unbound().unwrap();
    ///     sender.connect("/tmp/dgram").await.unwrap();
    ///     sender.send(&[1; 1]).await.unwrap();
    ///     let mut buf = vec![0; 32];
    ///     let sz = receiver.peek(&mut buf).await.unwrap();
    ///     assert_eq!(sz, 1);
    /// })
    /// ```
    ///
    /// [`connect`]: UnixDatagram::connect
    pub async fn peek(&self, buf: &mut [u8]) -> Result<usize> {
        self.socket.peek(buf).await.map_err(Into::into)
    }

    /// Receives a single datagram message on the socket, without removing it
    /// from the queue. On success, returns the number of bytes read and the
    /// origin.
    ///
    /// The function must be called with valid byte array buf of sufficient size
    /// to hold the message bytes. If a message is too long to fit in the
    /// supplied buffer, excess bytes may be discarded.
    pub async fn peek_from(&self, buf: &mut [u8]) -> Result<(usize, UnixAddr)> {
        self.socket.peek_from(buf).await.map_err(Into::into)
    }

    /// Sets the read timeout to the timeout specified.
    ///
    /// If the value specified is [`None`], then read calls will block
    /// indefinitely. An [`Err`] is returned if the zero [`Duration`] is
    /// passed to this method.
    ///
    /// # Examples
    ///
    /// ```
    /// # use glommio::{net::UnixDatagram, LocalExecutor};
    /// # use std::time::Duration;
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let (socket, _peer) = UnixDatagram::pair().unwrap();
    /// socket
    ///     .set_read_timeout(Some(Duration::from_secs(1)))
    ///     .unwrap();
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
    /// ```
    /// # use glommio::{net::UnixDatagram, LocalExecutor};
    /// # use std::time::Duration;
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let (socket, _peer) = UnixDatagram::pair().unwrap();
    /// socket
    ///     .set_write_timeout(Some(Duration::from_secs(1)))
    ///     .unwrap();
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

    /// Returns the socket address of the remote peer this socket was connected
    /// to.
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        self.socket.socket.peer_addr().map_err(Into::into)
    }

    /// Returns the socket address of the local half of this Unix Datagram
    /// connection.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.socket.socket.local_addr().map_err(Into::into)
    }

    /// Receives a single datagram message on the socket.
    ///
    /// On success, returns the number of bytes read.  The function must be
    /// called with valid byte array buf of sufficient size to hold the
    /// message bytes. If a message is too long to fit in the supplied
    /// buffer, excess bytes may be discarded.
    ///
    /// The socket need not be connected: once [`connect`] has been called only
    /// datagrams from that peer arrive, and before that the next datagram from
    /// any sender is received.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixDatagram, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UnixDatagram::bind("/tmp/dgram").unwrap();
    ///     let sender = UnixDatagram::unbound().unwrap();
    ///     sender.connect("/tmp/dgram").await.unwrap();
    ///     sender.send(&[1; 1]).await.unwrap();
    ///     let mut buf = vec![0; 32];
    ///     let sz = receiver.recv(&mut buf).await.unwrap();
    ///     assert_eq!(sz, 1);
    /// })
    /// ```
    ///
    /// [`connect`]: UnixDatagram::connect
    pub async fn recv(&self, buf: &mut [u8]) -> Result<usize> {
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
    /// ```no_run
    /// use glommio::{net::UnixDatagram, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UnixDatagram::bind("/tmp/dgram").unwrap();
    ///     let sender = UnixDatagram::unbound().unwrap();
    ///     sender.send_to(&[1; 1], "/tmp/dgram").await.unwrap();
    ///     let mut buf = vec![0; 32];
    ///     let (sz, _addr) = receiver.recv_from(&mut buf).await.unwrap();
    ///     assert_eq!(sz, 1);
    /// })
    /// ```
    pub async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, UnixAddr)> {
        self.socket.recv_from(buf).await.map_err(Into::into)
    }

    /// Sends data on the socket to the given address. On success, returns the
    /// number of bytes written.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixDatagram, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let sender = UnixDatagram::unbound().unwrap();
    ///     sender.send_to(&[1; 1], "/tmp/dgram").await.unwrap();
    /// })
    /// ```
    pub async fn send_to<A: AsRef<Path>>(&self, buf: &[u8], addr: A) -> Result<usize> {
        let addr = nix::sys::socket::UnixAddr::new(addr.as_ref()).map_err(io::Error::from)?;
        self.socket.send_to(buf, addr).await.map_err(Into::into)
    }

    /// Sends data on the socket to the remote address to which it is connected.
    ///
    /// [`UnixDatagram::connect`] will connect this socket to a remote address.
    /// This method will fail if the socket is not connected.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{net::UnixDatagram, LocalExecutor};
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let receiver = UnixDatagram::bind("/tmp/dgram").unwrap();
    ///     let sender = UnixDatagram::unbound().unwrap();
    ///     sender.connect("/tmp/dgram").await.unwrap();
    ///     sender.send(&[1; 1]).await.unwrap();
    /// })
    /// ```
    ///
    /// `[UnixDatagram::connect`]: UnixDatagram::connect
    pub async fn send(&self, buf: &[u8]) -> Result<usize> {
        self.socket.send(buf).await.map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Connects to `listener` while an `accept` is in flight, then drops the
    /// accept, letting its completion be reaped before the drop or after it.
    /// Returns whether the client saw its connection closed.
    async fn cancel_accept_with_a_client_waiting(name: &str, reaped_before_drop: bool) -> bool {
        let sock = std::env::temp_dir().join(format!("glommio-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let mut client = {
            let accept = listener.accept();
            futures_lite::pin!(accept);
            assert!(futures_lite::future::poll_once(&mut accept).await.is_none());
            crate::timer::sleep(std::time::Duration::from_millis(10)).await;
            let client = std::os::unix::net::UnixStream::connect(&sock).unwrap();
            if reaped_before_drop {
                crate::timer::sleep(std::time::Duration::from_millis(10)).await;
            } else {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            client
        };
        crate::timer::sleep(std::time::Duration::from_millis(20)).await;
        let _ = std::fs::remove_file(&sock);
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        loop {
            match std::io::Read::read(&mut client, &mut [0u8; 1]) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                read => return matches!(read, Ok(0)),
            }
        }
    }

    /// Guards against an accept that completed before its future was dropped
    /// keeping the connection it took open.
    #[test]
    fn a_cancelled_accept_closes_a_connection_it_already_took() {
        test_executor!(async move {
            assert!(
                cancel_accept_with_a_client_waiting("accept-reaped", true).await,
                "the connection stayed open"
            );
        });
    }

    /// Guards against an accept whose completion arrives after its future was
    /// dropped keeping the connection it took open.
    #[test]
    fn a_cancelled_accept_closes_a_connection_that_completes_later() {
        test_executor!(async move {
            assert!(
                cancel_accept_with_a_client_waiting("accept-late", false).await,
                "the connection stayed open"
            );
        });
    }

    #[test]
    fn recv_from_an_unnamed_peer_that_had_not_sent_yet() {
        test_executor!(async move {
            let (a, b) = UnixDatagram::pair().unwrap();
            let b = Rc::new(b);
            let receiving = crate::spawn_local({
                let b = b.clone();
                async move {
                    let mut buf = [0u8; 16];
                    let (n, addr) = b.recv_from(&mut buf).await.unwrap();
                    assert_eq!(&buf[..n], b"hi");
                    assert!(addr.path().is_none());
                }
            })
            .detach();
            crate::timer::sleep(std::time::Duration::from_millis(20)).await;
            a.send(b"hi").await.unwrap();
            receiving.await.unwrap();
        });
    }
    use crate::{enclose, test_utils::*};
    use futures_lite::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    use std::cell::Cell;

    macro_rules! unix_socket_test {
        ( $name:ident, $dir:ident, $code:block) => {
            #[test]
            fn $name() {
                let td = make_tmp_test_directory(&format!("uds-{}", stringify!($name)));
                let $dir = td.path.clone();
                test_executor!(async move { $code });
            }
        };
    }

    unix_socket_test!(send_to_through_the_ring_sends_the_whole_datagram, dir, {
        let path = dir.join("rx");
        let receiver = UnixDatagram::bind(&path).unwrap();
        let sender = UnixDatagram::unbound().unwrap();
        sender.socket.tx_yolo.set(false);
        let sent = sender.send_to(&[7u8; 100], &path).await.unwrap();
        assert_eq!(sent, 100);
        let mut buf = [0u8; 256];
        let n = receiver.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &[7u8; 100]);
    });

    unix_socket_test!(write_vectored_writes_every_slice, dir, {
        let mut file = dir.clone();
        file.push("name");

        let listener = UnixListener::bind(&file).unwrap();
        let addr = listener.local_addr().unwrap();
        let addr = addr.as_pathname().unwrap().to_owned();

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

        let first = &b"one"[..];
        let second = &b"two"[..];
        let whole: Vec<u8> = [first, second].concat();

        let mut client = UnixStream::connect(&addr).await.unwrap();
        let written = client
            .write_vectored(&[IoSlice::new(first), IoSlice::new(second)])
            .await
            .unwrap();

        assert_eq!(written, whole.len());
        client.close().await.unwrap();
        assert_eq!(server.await.unwrap(), whole);
    });

    unix_socket_test!(connect_local_server, dir, {
        let mut file = dir.clone();
        file.push("name");

        let listener = UnixListener::bind(&file).unwrap();
        let addr = listener.local_addr().unwrap();
        let addr = addr.as_pathname().unwrap();
        let coord = Rc::new(Cell::new(0));

        let listener_handle = crate::spawn_local(enclose! { (coord) async move {
            coord.set(1);
            listener.accept().await.unwrap();
        }})
        .detach();

        while coord.get() != 1 {
            crate::executor().yield_task_queue_now().await;
        }
        UnixStream::connect(&addr).await.unwrap();
        listener_handle.await.unwrap();
    });

    unix_socket_test!(pair, _dir, {
        let (mut p1, mut p2) = UnixStream::pair().unwrap();
        let sz = p1.write(&[65u8; 1]).await.unwrap();
        assert_eq!(sz, 1);
        let mut buf = [0u8; 1];
        let sz = p2.read(&mut buf).await.unwrap();
        assert_eq!(sz, 1);
        assert_eq!(buf[0], 65);
    });

    unix_socket_test!(read_until, dir, {
        let mut file = dir.clone();
        file.push("name");

        let listener = UnixListener::bind(&file).unwrap();

        let listener_handle = crate::spawn_local(async move {
            let mut stream = listener.accept().await?.buffered();
            let mut buf = Vec::new();
            stream.read_until(10, &mut buf).await?;
            io::Result::Ok(buf.len())
        })
        .detach();

        let mut stream = UnixStream::connect(&file).await.unwrap();

        let vec = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let b = stream.write(&vec).await.unwrap();
        assert_eq!(b, 10);
        assert_eq!(listener_handle.await.unwrap().unwrap(), 10);
    });

    unix_socket_test!(datagram_pair_ping_pong, _dir, {
        let (p1, p2) = UnixDatagram::pair().unwrap();
        let sz = p1.send(&[65u8; 1]).await.unwrap();
        assert_eq!(sz, 1);
        let mut buf = [0u8; 1];
        let sz = p2.recv(&mut buf).await.unwrap();
        assert_eq!(sz, 1);
        assert_eq!(buf[0], 65);
    });

    unix_socket_test!(datagram_send_recv, dir, {
        let mut file = dir.clone();
        file.push("name");

        let p1 = UnixDatagram::bind(&file).unwrap();
        let p2 = UnixDatagram::unbound().unwrap();
        p2.connect(&file).await.unwrap();
        p2.send(b"msg1").await.unwrap();

        let mut buf = [0u8; 10];
        let sz = p1.recv(&mut buf).await.unwrap();
        assert_eq!(sz, 4);
    });

    unix_socket_test!(datagram_send_to_recv_from, dir, {
        let mut file = dir.clone();
        file.push("name");

        let p1 = UnixDatagram::bind(&file).unwrap();
        let p2 = UnixDatagram::unbound().unwrap();
        p2.send_to(b"msg1", &file).await.unwrap();

        let mut buf = [0u8; 10];
        let (sz, addr) = p1.recv_from(&mut buf).await.unwrap();
        assert_eq!(sz, 4);
        assert!(addr.path().is_none());
    });

    unix_socket_test!(a_path_too_long_for_an_address_reports_enametoolong, dir, {
        let path = dir.join("x".repeat(200));
        let errno = |err: crate::GlommioError<()>| io::Error::from(err).raw_os_error();

        let err = UnixStream::connect(&path).await.unwrap_err();
        assert_eq!(errno(err), Some(libc::ENAMETOOLONG), "UnixStream::connect");

        let socket = UnixDatagram::unbound().unwrap();
        let err = socket.connect(&path).await.unwrap_err();
        assert_eq!(
            errno(err),
            Some(libc::ENAMETOOLONG),
            "UnixDatagram::connect"
        );

        let err = socket.send_to(b"x", &path).await.unwrap_err();
        assert_eq!(
            errno(err),
            Some(libc::ENAMETOOLONG),
            "UnixDatagram::send_to"
        );
    });

    unix_socket_test!(
        peek_on_a_bound_unconnected_datagram_socket_sees_the_next_message,
        dir,
        {
            let path = dir.join("dgram");
            let receiver = UnixDatagram::bind(&path).unwrap();
            let sender = UnixDatagram::unbound().unwrap();
            sender.connect(&path).await.unwrap();
            sender.send(&[1; 1]).await.unwrap();

            let mut buf = vec![0; 32];
            assert_eq!(receiver.peek(&mut buf).await.unwrap(), 1);
            assert_eq!(receiver.recv(&mut buf).await.unwrap(), 1);
        }
    );

    unix_socket_test!(datagram_connect_unbounded, dir, {
        let mut file = dir.clone();
        file.push("name");
        let _p1 = UnixDatagram::bind(&file).unwrap();
        let p2 = UnixDatagram::unbound().unwrap();
        p2.connect(&file).await.unwrap();
    });

    /// A read from a peer that never writes ends in `TimedOut`, and a zero
    /// timeout is refused as it is on `TcpStream`.
    #[test]
    fn a_unix_stream_read_times_out_on_a_silent_peer() {
        test_executor!(async move {
            let (mut stream, _silent) = UnixStream::pair().unwrap();
            assert!(stream.set_read_timeout(Some(Duration::ZERO)).is_err());
            assert_eq!(stream.read_timeout(), None);
            stream
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let read = crate::timer::timeout(Duration::from_secs(5), async {
                Ok(stream.read(&mut [0u8; 8]).await)
            })
            .await
            .expect("the read timeout never fired");
            assert_eq!(read.unwrap_err().kind(), io::ErrorKind::TimedOut);
        });
    }

    /// A buffered stream keeps the timeout set before it was buffered.
    #[test]
    fn a_buffered_unix_stream_read_times_out_on_a_silent_peer() {
        test_executor!(async move {
            let (stream, _silent) = UnixStream::pair().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let mut stream = stream.buffered();
            assert_eq!(stream.read_timeout(), Some(Duration::from_millis(100)));
            let read = crate::timer::timeout(Duration::from_secs(5), async {
                Ok(stream.read(&mut [0u8; 8]).await)
            })
            .await
            .expect("the read timeout never fired");
            assert_eq!(read.unwrap_err().kind(), io::ErrorKind::TimedOut);
        });
    }

    #[test]
    fn a_unix_read_half_read_times_out_on_a_silent_peer() {
        test_executor!(async move {
            let (stream, _silent) = UnixStream::pair().unwrap();
            let (mut rx, _tx) = stream.split();
            rx.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let read = crate::timer::timeout(Duration::from_secs(5), async {
                Ok(rx.read(&mut [0u8; 8]).await)
            })
            .await
            .expect("the read timeout never fired");
            assert_eq!(read.unwrap_err().kind(), io::ErrorKind::TimedOut);
        });
    }

    /// Writes into a peer that never reads fill the socket buffer, and the
    /// write that finds it full ends in `TimedOut`.
    #[test]
    fn a_unix_write_half_write_times_out_on_a_peer_that_stops_reading() {
        test_executor!(async move {
            let (stream, _silent) = UnixStream::pair().unwrap();
            let (_rx, mut tx) = stream.split();
            tx.set_write_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let chunk = vec![0u8; 64 * 1024];
            let err = crate::timer::timeout(Duration::from_secs(5), async {
                loop {
                    if let Err(err) = tx.write(&chunk).await {
                        return Ok(err);
                    }
                }
            })
            .await
            .expect("the write timeout never fired");
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        });
    }

    #[test]
    fn a_unix_datagram_recv_times_out_on_a_silent_peer() {
        test_executor!(async move {
            let (socket, _silent) = UnixDatagram::pair().unwrap();
            assert!(socket.set_read_timeout(Some(Duration::ZERO)).is_err());
            socket
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let recv = crate::timer::timeout(Duration::from_secs(5), async {
                Ok(socket.recv(&mut [0u8; 8]).await)
            })
            .await
            .expect("the recv timeout never fired");
            assert_eq!(
                io::Error::from(recv.unwrap_err()).kind(),
                io::ErrorKind::TimedOut
            );
        });
    }

    #[test]
    fn a_unix_datagram_peek_times_out_on_a_silent_peer() {
        test_executor!(async move {
            let (socket, _silent) = UnixDatagram::pair().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let peek = crate::timer::timeout(Duration::from_secs(2), async {
                Ok(socket.peek(&mut [0u8; 8]).await)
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
    fn a_unix_datagram_peek_leaves_a_queued_datagram_for_recv() {
        test_executor!(async move {
            let (receiver, sender) = UnixDatagram::pair().unwrap();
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

    /// `poll_shutdown` ends the write direction, so the peer reads end of
    /// file.
    #[test]
    fn a_unix_stream_poll_shutdown_ends_the_write_direction() {
        test_executor!(async move {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            poll_fn(|cx| stream.poll_shutdown(cx, Shutdown::Write))
                .await
                .unwrap();
            assert_eq!(peer.read(&mut [0u8; 8]).await.unwrap(), 0);
        });
    }

    /// A connection already queued is accepted on the first poll, without
    /// waiting for the ring, and is closed on exec like one accepted
    /// through it. The preempt timer is long, since a preemption due would
    /// send the accept to the ring.
    #[test]
    fn a_queued_unix_connection_is_accepted_without_the_ring() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .preempt_timer(Duration::from_secs(10))
            .make()
            .unwrap();
        ex.run(async move {
            let td = make_tmp_test_directory("uds-queued-accept");
            let path = td.path.join("listener");
            let listener = UnixListener::bind(&path).unwrap();
            let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
            let stream = futures_lite::future::poll_once(listener.accept())
                .await
                .expect("the accept waited for the ring")
                .unwrap();
            let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0, "F_GETFD failed on the accepted socket");
            assert_eq!(
                flags & libc::FD_CLOEXEC,
                libc::FD_CLOEXEC,
                "the accepted socket leaks across exec"
            );
        });
    }

    #[test]
    fn an_accepted_unix_stream_from_an_unbound_peer_is_unnamed() {
        test_executor!(async move {
            let td = make_tmp_test_directory("uds-accepted-peer");
            let path = td.path.join("listener");
            let listener = UnixListener::bind(&path).unwrap();
            let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
            let accepted = listener.shared_accept().await.unwrap();
            assert!(accepted.peer_addr().unwrap().is_unnamed());
            accepted.bind_to_executor();
        });
    }

    fn kind(err: crate::GlommioError<()>) -> io::ErrorKind {
        io::Error::from(err).kind()
    }

    /// The kernel ends a socket path at its first NUL, so binding `lis\0ten`
    /// would create `lis`. The bind is refused instead, as a file open is.
    #[test]
    fn a_listener_refuses_a_path_with_an_interior_nul() {
        test_executor!(async move {
            let td = make_tmp_test_directory("uds-listener-nul");
            let err = UnixListener::bind(td.path.join("lis\0ten")).unwrap_err();
            assert_eq!(kind(err), io::ErrorKind::InvalidInput);
            assert!(!td.path.join("lis").exists(), "bound the truncated path");
        });
    }

    /// As for a listener, a datagram bind would otherwise create the file
    /// named by the path up to its first NUL.
    #[test]
    fn a_datagram_bind_refuses_a_path_with_an_interior_nul() {
        test_executor!(async move {
            let td = make_tmp_test_directory("uds-dgram-nul");
            let err = UnixDatagram::bind(td.path.join("dg\0ram")).unwrap_err();
            assert_eq!(kind(err), io::ErrorKind::InvalidInput);
            assert!(!td.path.join("dg").exists(), "bound the truncated path");
        });
    }

    /// A listener sits at the truncated path, so a connect that cut the name
    /// short would reach it.
    #[test]
    fn a_stream_connect_refuses_a_path_with_an_interior_nul() {
        test_executor!(async move {
            let td = make_tmp_test_directory("uds-connect-nul");
            let _listener = UnixListener::bind(td.path.join("lis")).unwrap();
            let err = UnixStream::connect(td.path.join("lis\0ten"))
                .await
                .unwrap_err();
            assert_eq!(kind(err), io::ErrorKind::InvalidInput);
        });
    }

    /// A socket sits at the truncated path, so a connect that cut the name
    /// short would reach it.
    #[test]
    fn a_datagram_connect_refuses_a_path_with_an_interior_nul() {
        test_executor!(async move {
            let td = make_tmp_test_directory("uds-dgram-connect-nul");
            let _receiver = UnixDatagram::bind(td.path.join("dg")).unwrap();
            let sender = UnixDatagram::unbound().unwrap();
            let err = sender.connect(td.path.join("dg\0ram")).await.unwrap_err();
            assert_eq!(kind(err), io::ErrorKind::InvalidInput);
        });
    }

    /// A socket sits at the truncated path, so a send that cut the name
    /// short would deliver to it.
    #[test]
    fn a_datagram_send_to_refuses_a_path_with_an_interior_nul() {
        test_executor!(async move {
            let td = make_tmp_test_directory("uds-send-to-nul");
            let _receiver = UnixDatagram::bind(td.path.join("dg")).unwrap();
            let sender = UnixDatagram::unbound().unwrap();
            let err = sender
                .send_to(b"x", td.path.join("dg\0ram"))
                .await
                .unwrap_err();
            assert_eq!(kind(err), io::ErrorKind::InvalidInput);
        });
    }

    /// A leading NUL names a Linux abstract address rather than a file. Its
    /// name is as long as the address says, so a NUL inside it is kept and
    /// nothing is cut short.
    #[test]
    fn a_leading_nul_still_binds_an_abstract_address() {
        use std::os::linux::net::SocketAddrExt;

        test_executor!(async move {
            let name = format!("glommio-abstract\0{}", std::process::id());
            let path = format!("\0{name}");

            let listener = UnixListener::bind(format!("{path}-stream")).unwrap();
            assert_eq!(
                listener.local_addr().unwrap().as_abstract_name(),
                Some(format!("{name}-stream").as_bytes())
            );

            let socket = UnixDatagram::bind(format!("{path}-dgram")).unwrap();
            assert_eq!(
                socket.local_addr().unwrap().as_abstract_name(),
                Some(format!("{name}-dgram").as_bytes())
            );
        });
    }

    /// `read_uninit`, `read_vec`, and (with `bytes`) `read_buf` work across
    /// `UnixStream` and `UnixReadHalf`.
    ///
    /// `scratch` is pre-filled with initialized `0x55` sentinel bytes before
    /// `read_uninit`, and `read_uninit` never writes uninitialized bytes into
    /// the unread tail (`scratch[11..]`), so reading each tail element via
    /// `MaybeUninit::assume_init` is sound.
    #[test]
    fn read_uninit_and_read_vec_unix_stream_and_half() {
        test_executor!(async move {
            let (mut writer, mut reader) = UnixStream::pair().unwrap();
            writer.write_all(b"unix-uninit").await.unwrap();

            let mut scratch = [MaybeUninit::new(0x55u8); 32];
            let got = reader.read_uninit(&mut scratch).await.unwrap();
            assert_eq!(got, b"unix-uninit");
            for tail in &scratch[11..] {
                assert_eq!(unsafe { tail.assume_init() }, 0x55);
            }

            let (mut rx, _tx) = reader.split();
            writer.write_all(b"-vec").await.unwrap();
            let mut v = Vec::with_capacity(16);
            let n = rx.read_vec(&mut v).await.unwrap();
            assert_eq!(n, 4);
            assert_eq!(&v, b"-vec");

            #[cfg(feature = "bytes")]
            {
                let mut bm = bytes::BytesMut::with_capacity(16);
                writer.write_all(b"-buf").await.unwrap();
                let n = rx.read_buf(&mut bm).await.unwrap();
                assert_eq!(n, 4);
                assert_eq!(&bm[..], b"-buf");
            }

            drop(writer);
            assert!(rx.read_uninit(&mut scratch).await.unwrap().is_empty());
        });
    }

    /// `UnixStream::write_all_vectored` and `UnixWriteHalf::write_all_vectored`
    /// skip empty slices, handle large framed writes forcing partial writes,
    /// honor write timeouts, and report `BrokenPipe` on a closed peer.
    #[test]
    fn unix_write_all_vectored_and_write_half_parity() {
        test_executor!(async move {
            let (mut tx, mut rx) = UnixStream::pair().unwrap();

            tx.write_all_vectored(&mut []).await.unwrap();
            tx.write_all_vectored(&mut [IoSlice::new(&[]), IoSlice::new(&[])])
                .await
                .unwrap();

            let payload: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 241) as u8).collect();
            let header = (payload.len() as u32).to_be_bytes();
            let expected_len = header.len() + payload.len();

            let reader = crate::spawn_local(async move {
                let mut got = Vec::with_capacity(expected_len * 2);
                rx.read_to_end(&mut got).await.unwrap();
                got
            })
            .detach();

            let mut frame1 = [
                IoSlice::new(&[]),
                IoSlice::new(&header),
                IoSlice::new(&[]),
                IoSlice::new(&payload),
                IoSlice::new(&[]),
            ];
            tx.write_all_vectored(&mut frame1).await.unwrap();

            let (_rx_half, mut tx_half) = tx.split();
            let mut frame2 = [IoSlice::new(&header), IoSlice::new(&payload)];
            tx_half.write_all_vectored(&mut frame2).await.unwrap();
            tx_half.close().await.unwrap();

            let received = reader.await.unwrap();
            assert_eq!(received.len(), expected_len * 2);
            assert_eq!(&received[..4], &header);
            assert_eq!(&received[4..expected_len], payload.as_slice());
            assert_eq!(&received[expected_len..expected_len + 4], &header);
            assert_eq!(&received[expected_len + 4..], payload.as_slice());
        });
    }

    /// A Unix stream write timeout fires during `write_all_vectored` when the
    /// peer does not drain the socket, and a closed peer fails with
    /// `BrokenPipe`.
    #[test]
    fn unix_write_all_vectored_timeout_and_broken_pipe() {
        test_executor!(async move {
            let (mut tx, _stalled_rx) = UnixStream::pair().unwrap();
            tx.set_write_timeout(Some(Duration::from_millis(30)))
                .unwrap();

            let header = [0x11u8; 4];
            let body = vec![0x22u8; 128 * 1024];
            let err = crate::timer::timeout(Duration::from_secs(5), async {
                for _ in 0..64 {
                    let mut bufs = [IoSlice::new(&header), IoSlice::new(&body)];
                    if let Err(err) = tx.write_all_vectored(&mut bufs).await {
                        return Ok(err);
                    }
                }
                panic!("unix write_all_vectored never filled the send buffer");
            })
            .await
            .expect("unix write_all_vectored write timeout never fired");
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");

            let (mut tx, rx) = UnixStream::pair().unwrap();
            drop(rx);
            let mut bufs = [IoSlice::new(b"hdr"), IoSlice::new(b"body")];
            let err = tx.write_all_vectored(&mut bufs).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
        });
    }

    /// Regression test for #124: `UnixDatagram` `peek`, `recv`, `peek_from`,
    /// and `recv_from` with an empty buffer must not panic inside the reactor
    /// on either the immediate `yolo` path or the blocking `io_uring` path,
    /// must wait for a datagram (honoring `read_timeout`), and must preserve
    /// peek vs. consume semantics.
    #[test]
    fn unix_datagram_empty_buffer_peek_and_recv_both_yolo_and_ring() {
        test_executor!(async move {
            let (a, b) = UnixDatagram::pair().unwrap();
            a.send(b"x").await.unwrap();
            assert_eq!(b.peek(&mut []).await.unwrap(), 0);
            let mut one = [0u8; 4];
            assert_eq!(b.recv(&mut one).await.unwrap(), 1);
            assert_eq!(&one[..1], b"x");

            a.send(b"drop_yolo").await.unwrap();
            assert_eq!(b.recv(&mut []).await.unwrap(), 0);
            a.send(b"after_yolo").await.unwrap();
            let mut buf = [0u8; 16];
            let n = b.recv(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"after_yolo");

            let delayed = crate::spawn_local(async move {
                crate::timer::Timer::new(Duration::from_millis(15)).await;
                a.send(b"ring_peek").await.unwrap();
                crate::timer::Timer::new(Duration::from_millis(15)).await;
                a.send(b"ring_drop").await.unwrap();
                a.send(b"ring_keep").await.unwrap();
                a
            });
            assert_eq!(b.peek(&mut []).await.unwrap(), 0);
            let n = b.recv(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"ring_peek");

            assert_eq!(b.recv(&mut []).await.unwrap(), 0);
            let n = b.recv(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"ring_keep");
            let _a = delayed.await;

            b.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
            let err: io::Error = b.peek(&mut []).await.unwrap_err().into();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            let err: io::Error = b.recv(&mut []).await.unwrap_err().into();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);

            let dir = make_tmp_test_directory("unix_dgram_empty_buf");
            let rx_path = dir.path.join("rx.sock");
            let tx_path = dir.path.join("tx.sock");
            let rx = UnixDatagram::bind(&rx_path).unwrap();
            let tx = UnixDatagram::bind(&tx_path).unwrap();

            tx.send_to(b"hello", &rx_path).await.unwrap();
            let (sz, addr) = rx.peek_from(&mut []).await.unwrap();
            assert_eq!(sz, 0);
            assert_eq!(addr.path(), Some(tx_path.as_path()));
            let (sz, addr) = rx.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..sz], b"hello");
            assert_eq!(addr.path(), Some(tx_path.as_path()));

            let rx_path_clone = rx_path.clone();
            let sender = crate::spawn_local(async move {
                crate::timer::Timer::new(Duration::from_millis(15)).await;
                tx.send_to(b"from_ring_peek", &rx_path_clone).await.unwrap();
                crate::timer::Timer::new(Duration::from_millis(15)).await;
                tx.send_to(b"from_ring_drop", &rx_path_clone).await.unwrap();
                tx.send_to(b"from_ring_keep", &rx_path_clone).await.unwrap();
                tx
            });
            let (sz, addr) = rx.peek_from(&mut []).await.unwrap();
            assert_eq!(sz, 0);
            assert_eq!(addr.path(), Some(tx_path.as_path()));
            let (sz, _) = rx.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..sz], b"from_ring_peek");

            let (sz, addr) = rx.recv_from(&mut []).await.unwrap();
            assert_eq!(sz, 0);
            assert_eq!(addr.path(), Some(tx_path.as_path()));
            let (sz, _) = rx.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..sz], b"from_ring_keep");
            let _tx = sender.await;

            rx.set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let err: io::Error = rx.peek_from(&mut []).await.unwrap_err().into();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            let err: io::Error = rx.recv_from(&mut []).await.unwrap_err().into();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        });
    }
}
