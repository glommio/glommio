//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use crate::{
    sys::{DmaBuffer, Source, SourceType},
    ByteSliceMutExt, Reactor,
};
use nix::sys::socket::{MsgFlags, SockaddrLike};
use std::{
    cell::Cell,
    io,
    os::unix::io::{AsRawFd, FromRawFd, RawFd},
    rc::{Rc, Weak},
    time::Duration,
};

const DEFAULT_BUFFER_SIZE: usize = 8192;

use crate::Result;

/// Immediate outcome of initiating a datagram `send_to` without keeping a
/// [`nix::sys::socket::SockaddrStorage`] live across an `.await` boundary.
pub(crate) enum SendToStart {
    Ready(io::Result<usize>),
    Pending(Source),
}

#[derive(Debug)]
pub struct GlommioDatagram<S: AsRawFd + FromRawFd + From<socket2::Socket>> {
    pub(crate) reactor: Weak<Reactor>,
    pub(crate) socket: S,

    pub(crate) write_timeout: Cell<Option<Duration>>,
    pub(crate) read_timeout: Cell<Option<Duration>>,

    /// You only live once, you've got no time to block! If this is set to
    /// true, try a direct non-blocking syscall; otherwise schedule for
    /// sending later over the ring.
    ///
    /// If you are familiar with high throughput networking code you might
    /// have seen similar techniques with names such as "optimistic"
    /// "speculative" or things like that. But frankly "yolo" is such a better
    /// name. Calling this "yolo" is likely glommio's biggest contribution to
    /// humankind.
    pub(crate) tx_yolo: Cell<bool>,
    pub(crate) rx_yolo: Cell<bool>,
    pub(crate) tx_consecutive: Cell<bool>,
    pub(crate) rx_consecutive: Cell<bool>,

    pub(crate) rx_buf_size: usize,
}

impl<S: AsRawFd + FromRawFd + From<socket2::Socket>> From<socket2::Socket> for GlommioDatagram<S> {
    fn from(socket: socket2::Socket) -> GlommioDatagram<S> {
        let socket = socket.into();
        GlommioDatagram {
            reactor: Rc::downgrade(&crate::executor().reactor()),
            socket,
            tx_yolo: Cell::new(true),
            rx_yolo: Cell::new(true),
            tx_consecutive: Cell::new(false),
            rx_consecutive: Cell::new(false),
            write_timeout: Cell::new(None),
            read_timeout: Cell::new(None),
            rx_buf_size: DEFAULT_BUFFER_SIZE,
        }
    }
}

impl<S: AsRawFd + FromRawFd + From<socket2::Socket>> AsRawFd for GlommioDatagram<S> {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}

impl<S: FromRawFd + AsRawFd + From<socket2::Socket>> FromRawFd for GlommioDatagram<S> {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
        let socket = socket2::Socket::from_raw_fd(fd);
        GlommioDatagram::from(socket)
    }
}

impl<S: AsRawFd + FromRawFd + From<socket2::Socket>> GlommioDatagram<S> {
    async fn consume_receive_buffer(&self, source: Source, buf: &mut [u8]) -> io::Result<usize> {
        let sz = source.collect_rw().await?;
        match source.extract_source_type() {
            SourceType::SockRecv(mut src) => {
                if let Some(mut src) = src.take() {
                    src.trim_to_size(sz);
                    buf[0..sz].copy_from_slice(&src.as_bytes()[0..sz]);
                } else {
                    assert_eq!(sz, 0);
                }
            }
            _ => unreachable!(),
        }
        self.rx_yolo.set(true);
        Ok(sz)
    }

    async fn maybe_yield_rx(&self) {
        if self.rx_yolo.get() && self.rx_consecutive.get() && crate::executor().need_preempt() {
            self.rx_consecutive.set(false);
            crate::executor().yield_if_needed().await;
        }
    }

    async fn maybe_yield_tx(&self) {
        if self.tx_yolo.get() && self.tx_consecutive.get() && crate::executor().need_preempt() {
            self.tx_consecutive.set(false);
            crate::executor().yield_if_needed().await;
        }
    }

    pub(crate) async fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.maybe_yield_rx().await;
        match self.yolo_peek(buf) {
            Some(x) => {
                self.rx_consecutive.set(true);
                x
            }
            None => {
                self.rx_consecutive.set(false);
                self.recv_blocking(buf, MsgFlags::MSG_PEEK).await
            }
        }
    }

    pub(crate) async fn peek_from<T: SockaddrLike>(
        &self,
        buf: &mut [u8],
    ) -> io::Result<(usize, T)> {
        self.maybe_yield_rx().await;
        match self.yolo_recvmsg(buf, MsgFlags::MSG_PEEK) {
            Some(res) => {
                self.rx_consecutive.set(true);
                res
            }
            None => {
                self.rx_consecutive.set(false);
                self.recv_from_blocking(buf, MsgFlags::MSG_PEEK).await
            }
        }
    }

    pub(crate) async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.maybe_yield_rx().await;
        match self.yolo_rx(buf) {
            Some(x) => {
                self.rx_consecutive.set(true);
                x
            }
            None => {
                self.rx_consecutive.set(false);
                self.recv_blocking(buf, MsgFlags::empty()).await
            }
        }
    }

    /// Receives a datagram with `MSG_TRUNC`, returning `(copied_len, truncated)`
    /// where `copied_len` is clamped to `buf.len()` so oversized datagrams never
    /// panic on copy and `truncated` is `true` when the kernel reported a real
    /// datagram length strictly larger than the receive buffer.
    pub(crate) async fn recv_with_trunc(&self, buf: &mut [u8]) -> io::Result<(usize, bool)> {
        self.maybe_yield_rx().await;
        match self.yolo_rx_with_trunc(buf) {
            Some(res) => {
                self.rx_consecutive.set(true);
                res
            }
            None => {
                self.rx_consecutive.set(false);
                let source = self.reactor.upgrade().unwrap().rushed_recv(
                    self.socket.as_raw_fd(),
                    buf.len(),
                    MsgFlags::MSG_TRUNC,
                    self.read_timeout.get(),
                )?;
                let real_len = source.collect_rw().await?;
                let copied = match source.extract_source_type() {
                    SourceType::SockRecv(mut dma) => {
                        if let Some(mut dma) = dma.take() {
                            let copied = real_len.min(buf.len()).min(dma.len());
                            dma.trim_to_size(copied);
                            buf[..copied].copy_from_slice(&dma.as_bytes()[..copied]);
                            copied
                        } else {
                            0
                        }
                    }
                    _ => unreachable!(),
                };
                self.rx_yolo.set(true);
                Ok((copied, real_len > copied))
            }
        }
    }

    async fn recv_blocking(&self, buf: &mut [u8], flags: MsgFlags) -> io::Result<usize> {
        let source = self.reactor.upgrade().unwrap().rushed_recv(
            self.socket.as_raw_fd(),
            buf.len(),
            flags,
            self.read_timeout.get(),
        )?;
        self.consume_receive_buffer(source, buf).await
    }

    /// Receives a datagram and peer address over `io_uring` (`IORING_OP_RECVMSG`).
    ///
    /// # Safety
    ///
    /// `storage.into_sockaddr()` is only invoked after `source.collect_rw().await?`
    /// returns `Ok(sz)`, guaranteeing that the kernel has retired the `recvmsg`
    /// SQE with a successful completion, will no longer write to `storage`, and
    /// has initialized `msg_name[..hdr.msg_namelen]` with a valid peer address
    /// (or set `hdr.msg_namelen == 0` for an unnamed peer).
    pub(crate) async fn recv_from_blocking<T: SockaddrLike>(
        &self,
        buf: &mut [u8],
        flags: MsgFlags,
    ) -> io::Result<(usize, T)> {
        let source = self.reactor.upgrade().unwrap().rushed_recvmsg(
            self.socket.as_raw_fd(),
            buf.len(),
            flags,
            self.read_timeout.get(),
        )?;
        let sz = source.collect_rw().await?;
        match source.extract_source_type() {
            SourceType::SockRecvMsg(mut src, storage) => {
                if let Some(mut src) = src.take() {
                    src.trim_to_size(sz);
                    buf[0..sz].copy_from_slice(&src.as_bytes()[0..sz]);
                } else {
                    assert_eq!(sz, 0);
                }
                let addr = unsafe { storage.into_sockaddr()? };
                self.rx_yolo.set(true);
                Ok((sz, addr))
            }
            _ => unreachable!(),
        }
    }

    pub(crate) fn set_write_timeout(&self, dur: Option<Duration>) -> Result<()> {
        if let Some(dur) = dur.as_ref() {
            if dur.as_nanos() == 0 {
                return Err(io::Error::from_raw_os_error(libc::EINVAL).into());
            }
        }
        self.write_timeout.set(dur);
        Ok(())
    }

    pub(crate) fn set_read_timeout(&self, dur: Option<Duration>) -> Result<()> {
        if let Some(dur) = dur.as_ref() {
            if dur.as_nanos() == 0 {
                return Err(io::Error::from_raw_os_error(libc::EINVAL).into());
            }
        }
        self.read_timeout.set(dur);
        Ok(())
    }

    pub(crate) fn write_timeout(&self) -> Option<Duration> {
        self.write_timeout.get()
    }

    pub(crate) fn read_timeout(&self) -> Option<Duration> {
        self.read_timeout.get()
    }

    pub(crate) async fn recv_from<T: SockaddrLike>(
        &self,
        buf: &mut [u8],
    ) -> io::Result<(usize, T)> {
        self.maybe_yield_rx().await;
        match self.yolo_recvmsg(buf, MsgFlags::empty()) {
            Some(res) => {
                self.rx_consecutive.set(true);
                res
            }
            None => {
                self.rx_consecutive.set(false);
                self.recv_from_blocking(buf, MsgFlags::empty()).await
            }
        }
    }

    pub(crate) fn start_send_to_blocking(
        &self,
        buf: &[u8],
        sockaddr: impl nix::sys::socket::SockaddrLike,
    ) -> io::Result<Source> {
        let mut dma = self.allocate_buffer(buf.len());
        assert_eq!(dma.write_at(0, buf), buf.len());
        self.reactor.upgrade().unwrap().rushed_sendmsg(
            self.socket.as_raw_fd(),
            dma,
            sockaddr,
            self.write_timeout.get(),
        )
    }

    pub(crate) fn start_send_to(
        &self,
        buf: &[u8],
        addr: impl nix::sys::socket::SockaddrLike,
    ) -> SendToStart {
        if let Some(res) = self.yolo_sendmsg(buf, &addr) {
            return SendToStart::Ready(res);
        }
        match self.start_send_to_blocking(buf, addr) {
            Ok(source) => SendToStart::Pending(source),
            Err(err) => SendToStart::Ready(Err(err)),
        }
    }

    pub(crate) async fn send_to_blocking(
        &self,
        buf: &[u8],
        sockaddr: impl nix::sys::socket::SockaddrLike,
    ) -> io::Result<usize> {
        let source = self.start_send_to_blocking(buf, sockaddr)?;
        let ret = source.collect_rw().await?;
        self.tx_yolo.set(true);
        Ok(ret)
    }

    pub(crate) async fn send_to(
        &self,
        buf: &[u8],
        addr: impl nix::sys::socket::SockaddrLike,
    ) -> io::Result<usize> {
        self.maybe_yield_tx().await;
        match self.yolo_sendmsg(buf, &addr) {
            Some(res) => {
                self.tx_consecutive.set(true);
                res
            }
            None => {
                self.tx_consecutive.set(false);
                self.send_to_blocking(buf, addr).await
            }
        }
    }

    pub(crate) async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        self.maybe_yield_tx().await;
        match self.yolo_tx(buf) {
            Some(r) => {
                self.tx_consecutive.set(true);
                r
            }
            None => {
                self.tx_consecutive.set(false);
                let mut dma = self.allocate_buffer(buf.len());
                assert_eq!(dma.write_at(0, buf), buf.len());
                let source = self.reactor.upgrade().unwrap().rushed_send(
                    self.socket.as_raw_fd(),
                    dma,
                    self.write_timeout.get(),
                )?;
                let ret = source.collect_rw().await?;
                self.tx_yolo.set(true);
                Ok(ret)
            }
        }
    }

    fn allocate_buffer(&self, size: usize) -> DmaBuffer {
        self.reactor.upgrade().unwrap().alloc_dma_buffer(size)
    }

    fn yolo_rx(&self, buf: &mut [u8]) -> Option<io::Result<usize>> {
        if self.rx_yolo.get() {
            super::yolo_recv(self.socket.as_raw_fd(), buf)
        } else {
            None
        }
        .or_else(|| {
            self.rx_yolo.set(false);
            None
        })
    }

    fn yolo_rx_with_trunc(&self, buf: &mut [u8]) -> Option<io::Result<(usize, bool)>> {
        if self.rx_yolo.get() {
            super::yolo_recv_with_trunc(self.socket.as_raw_fd(), buf)
        } else {
            None
        }
        .or_else(|| {
            self.rx_yolo.set(false);
            None
        })
    }

    fn yolo_peek(&self, buf: &mut [u8]) -> Option<io::Result<usize>> {
        if self.rx_yolo.get() {
            super::yolo_peek(self.socket.as_raw_fd(), buf)
        } else {
            None
        }
        .or_else(|| {
            self.rx_yolo.set(false);
            None
        })
    }

    fn yolo_recvmsg<T: SockaddrLike>(
        &self,
        buf: &mut [u8],
        flags: MsgFlags,
    ) -> Option<io::Result<(usize, T)>> {
        if self.rx_yolo.get() {
            super::yolo_recvmsg(self.socket.as_raw_fd(), buf, flags)
        } else {
            None
        }
        .or_else(|| {
            self.rx_yolo.set(false);
            None
        })
    }

    fn yolo_tx(&self, buf: &[u8]) -> Option<io::Result<usize>> {
        if self.tx_yolo.get() {
            super::yolo_send(self.socket.as_raw_fd(), buf)
        } else {
            None
        }
        .or_else(|| {
            self.tx_yolo.set(false);
            None
        })
    }

    fn yolo_sendmsg(
        &self,
        buf: &[u8],
        addr: &impl nix::sys::socket::SockaddrLike,
    ) -> Option<io::Result<usize>> {
        if self.tx_yolo.get() {
            super::yolo_sendmsg(self.socket.as_raw_fd(), buf, addr)
        } else {
            None
        }
        .or_else(|| {
            self.tx_yolo.set(false);
            None
        })
    }
}
