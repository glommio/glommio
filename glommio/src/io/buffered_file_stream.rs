//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.

use crate::{
    io::{BufferedFile, ScheduledSource},
    reactor::Reactor,
    sys::{IoBuffer, Source, Statx},
};
use futures_lite::{
    io::{AsyncBufRead, AsyncRead, AsyncSeek, AsyncWrite, SeekFrom},
    ready,
};
use pin_project_lite::pin_project;
use std::{
    convert::TryInto,
    io,
    os::unix::io::AsRawFd,
    pin::Pin,
    rc::{Rc, Weak},
    task::{Context, Poll, Waker},
};

use crate::Result;

/// Takes the source out of `slot` once its operation has completed. Until
/// then the source stays where it is and `cx` is registered to hear when it
/// does.
fn take_completed(slot: &mut Option<Source>, cx: &Context<'_>) -> Poll<Option<Source>> {
    if let Some(source) = slot.as_ref() {
        if source.result().is_none() {
            source.add_waiter_single(cx.waker());
            return Poll::Pending;
        }
    }
    Poll::Ready(slot.take())
}

/// [`take_completed`] for a read that may be shared with other consumers.
fn take_completed_read(
    slot: &mut Option<ScheduledSource>,
    cx: &Context<'_>,
) -> Poll<Option<ScheduledSource>> {
    if let Some(source) = slot.as_ref() {
        if source.result().is_none() {
            source.add_waiter_single(cx.waker());
            return Poll::Pending;
        }
    }
    Poll::Ready(slot.take())
}

pin_project! {
    #[derive(Debug)]
    /// Provides linear read access to a [`BufferedFile`].
    ///
    /// The [`StreamReader`] implements [`AsyncRead`] and [`AsyncBufRead`], which can offer the user with a convenient
    /// way of issuing reads. However, note that this mandates a copy between the OS page cache and
    /// an intermediary buffer before it reaches the user-specified buffer
    ///
    /// [`BufferedFile`]: struct.BufferedFile.html
    /// [`StreamReader`]: struct.StreamReader.html
    /// [`AsyncRead`]: https://docs.rs/futures/0.3.6/futures/io/trait.AsyncRead.html
    /// [`AsyncBufRead`]: https://docs.rs/futures/0.3.6/futures/io/trait.AsyncBufRead.html
    pub struct StreamReader {
        file: BufferedFile,
        file_pos: u64,
        max_pos: u64,
        io_source: Option<ScheduledSource>,
        seek_source: Option<Source>,
        buffer: Buffer,
        reactor: Weak<Reactor>,
    }
}

pin_project! {
    #[derive(Debug)]
    /// Standard input accessor. This implements [`AsyncRead`] and [`AsyncBufRead`]
    ///
    /// [`AsyncRead`]: https://docs.rs/futures/0.3.6/futures/io/trait.AsyncRead.html
    /// [`AsyncBufRead`]: https://docs.rs/futures/0.3.6/futures/io/trait.AsyncBufRead.html
    pub struct Stdin {
        source: Option<ScheduledSource>,
        buffer: Buffer,
        reactor: Weak<Reactor>,
    }
}

/// Allows asynchronous read access to the standard input
///
/// # Examples
///
/// ```no_run
/// use futures_lite::AsyncBufReadExt;
/// use glommio::{io::stdin, LocalExecutor};
///
/// let ex = LocalExecutor::default();
/// ex.run(async {
///     let mut sin = stdin();
///     loop {
///         let mut buf = String::new();
///         sin.read_line(&mut buf).await.unwrap();
///         println!("you just typed {buf}");
///     }
/// });
/// ```
pub fn stdin() -> Stdin {
    Stdin {
        source: None,
        buffer: Buffer::new(128),
        reactor: Rc::downgrade(&crate::executor().reactor()),
    }
}

#[derive(Debug)]
enum FileStatus {
    /// Open, can be closed.
    Open,
    /// We are closing it.
    Closing,
    /// It was closed, but the poll may still need to wake the writer to
    /// deliver the final result.
    Closed,
}

#[derive(Debug)]
/// Provides linear write access to a [`BufferedFile`].
///
/// The [`StreamWriter`] implements [`AsyncWrite`] and [`AsyncSeek`].
///
/// If a flush or close fails to write buffered bytes, the unwritten bytes
/// remain in the internal buffer so the caller can retry once the error
/// clears; under a persistent write error, `flush` and `close` continue
/// returning `Err` rather than silently discarding data (dropping the writer
/// releases the file and discards any remaining buffered bytes).
///
/// [`BufferedFile`]: struct.BufferedFile.html
/// [`StreamWriter`]: struct.StreamWriter.html
/// [`AsyncWrite`]: https://docs.rs/futures/0.3.6/futures/io/trait.AsyncWrite.html
/// [`AsyncSeek`]: https://docs.rs/futures/0.3.6/futures/io/trait.AsyncSeek.html
pub struct StreamWriter {
    file: Option<BufferedFile>,
    file_pos: u64,
    sync_on_close: bool,
    source: Option<Source>,
    seek_source: Option<Source>,
    buffer: Buffer,
    file_status: FileStatus,
    reactor: Weak<Reactor>,
}

#[derive(Debug)]
/// Builds a [`StreamReader`], allowing linear read access to a [`BufferedFile`]
///
/// [`BufferedFile`]: struct.BufferedFile.html
/// [`StreamReader`]: struct.StreamReader.html
pub struct StreamReaderBuilder {
    start: u64,
    end: u64,
    buffer_size: usize,
    file: BufferedFile,
}

#[derive(Debug)]
/// Builds a [`StreamWriter`], allowing linear write access to a
/// [`BufferedFile`]
///
/// [`BufferedFile`]: struct.BufferedFile.html
/// [`StreamWriter`]: struct.StreamWriter.html
pub struct StreamWriterBuilder {
    buffer_size: usize,
    sync_on_close: bool,
    file: BufferedFile,
}

#[derive(Debug)]
struct Buffer {
    max_buffer_size: usize,
    buffer_pos: usize,
    data: Vec<u8>,
}

/// We can use the same implementation for reads and writes but need to be
/// careful: For writes, `buffer_pos` is how much we have written, so we are
/// always interested in returning 0 -> `buffer_pos`.
///
/// For reads, `buffer_pos` means how much we have consumed, so we are
/// interested in returning `buffer_pos` -> `max_size`.
///
/// To avoid confusion we'll use `consumed_bytes()` for writes and
/// `unconsumed_bytes()`. The `as_bytes()` variants, closer to what one would
/// expect from the standard library, give raw access to the entire buffer and
/// are mostly used for filling the buffer.
impl Buffer {
    fn new(max_buffer_size: usize) -> Buffer {
        Buffer {
            buffer_pos: 0,
            data: Vec::with_capacity(max_buffer_size),
            max_buffer_size,
        }
    }

    fn replace_buffer(&mut self, buf: Vec<u8>) {
        self.buffer_pos = 0;
        self.data = buf;
    }

    fn replenish_buffer(&mut self, buf: &IoBuffer, len: usize) {
        use crate::ByteSliceExt;
        self.buffer_pos = 0;
        self.data.resize(len, 0u8);
        buf[..len].read_at(0, &mut self.data);
    }

    fn remaining_unconsumed_bytes(&self) -> usize {
        self.data.len() - self.buffer_pos
    }

    fn consume(&mut self, amt: usize) {
        self.buffer_pos += amt;
    }

    fn clear(&mut self) {
        self.buffer_pos = 0;
        self.data.clear();
    }

    /// Copies as many bytes as possible from `buf` to ourselves, returning
    /// how many bytes we copied.
    fn copy_from_buffer(&mut self, buf: &[u8]) -> usize {
        let max_size = self.max_buffer_size;
        let copy_size = std::cmp::min(max_size - self.data.len(), buf.len());
        self.data.extend_from_slice(&buf[0..copy_size]);
        self.buffer_pos += copy_size;
        copy_size
    }

    fn consumed_bytes(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.data)
    }

    fn unconsumed_bytes(&self) -> &[u8] {
        &self.data[self.buffer_pos..]
    }
}

impl StreamReader {
    /// Asynchronously closes the underlying file.
    pub async fn close(self) -> Result<()> {
        self.file.close().await
    }

    fn new(builder: StreamReaderBuilder) -> StreamReader {
        StreamReader {
            file: builder.file,
            file_pos: builder.start,
            max_pos: builder.end,
            io_source: None,
            seek_source: None,
            buffer: Buffer::new(builder.buffer_size),
            reactor: Rc::downgrade(&crate::executor().reactor()),
        }
    }
}

impl StreamReaderBuilder {
    /// Creates a new StreamReaderBuilder, given a [`BufferedFile`]
    ///
    /// Various properties can be set by using its `with` methods.
    ///
    /// A [`StreamReader`] can later be constructed from it by
    /// calling [`build`]
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{
    ///     io::{BufferedFile, StreamReaderBuilder},
    ///     LocalExecutor,
    /// };
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async {
    ///     let file = BufferedFile::open("myfile.txt").await.unwrap();
    ///     let _reader = StreamReaderBuilder::new(file).build();
    /// });
    /// ```
    /// [`BufferedFile`]: struct.BufferedFile.html
    /// [`StreamReader`]: struct.StreamReader.html
    /// [`build`]: #method.build
    #[must_use = "The builder must be built to be useful"]
    pub fn new(file: BufferedFile) -> StreamReaderBuilder {
        StreamReaderBuilder {
            start: 0,
            end: u64::MAX,
            buffer_size: 4 << 10,
            file,
        }
    }

    /// Define a starting position.
    ///
    /// Reads from the [`StreamReader`] will start from this position
    ///
    /// [`StreamReader`]: struct.StreamReader.html
    #[must_use = "The builder must be built to be useful"]
    pub fn with_start_pos(mut self, start: u64) -> Self {
        self.start = start;
        self
    }

    /// Define an end position.
    ///
    /// Reads from the [`StreamReader`] will end at this position even if the
    /// file is larger.
    ///
    /// [`StreamReader`]: struct.StreamReader.html
    #[must_use = "The builder must be built to be useful"]
    pub fn with_end_pos(mut self, end: u64) -> Self {
        self.end = end;
        self
    }

    /// Define the buffer size that will be used by the [`StreamReader`]
    ///
    /// [`StreamReader`]: struct.StreamReader.html
    #[must_use = "The builder must be built to be useful"]
    pub fn with_buffer_size(mut self, buffer_size: usize) -> Self {
        self.buffer_size = std::cmp::max(buffer_size, 1);
        self
    }

    /// Builds a [`StreamReader`] with the properties defined by this
    /// [`StreamReaderBuilder`]
    ///
    /// [`StreamReader`]: struct.StreamReader.html
    /// [`StreamReaderBuilder`]: struct.StreamReaderBuilder.html
    pub fn build(self) -> StreamReader {
        StreamReader::new(self)
    }
}

impl StreamWriterBuilder {
    /// Creates a new StreamWriterBuilder, given a [`BufferedFile`]
    ///
    /// Various properties can be set by using its `with` methods.
    ///
    /// A [`StreamWriter`] can later be constructed from it by
    /// calling [`build`]
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use glommio::{
    ///     io::{BufferedFile, StreamWriterBuilder},
    ///     LocalExecutor,
    /// };
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async {
    ///     let file = BufferedFile::create("myfile.txt").await.unwrap();
    ///     let _reader = StreamWriterBuilder::new(file).build();
    /// });
    /// ```
    /// [`BufferedFile`]: struct.BufferedFile.html
    /// [`StreamWriter`]: struct.StreamWriter.html
    /// [`build`]: #method.build
    #[must_use = "The builder must be built to be useful"]
    pub fn new(file: BufferedFile) -> StreamWriterBuilder {
        StreamWriterBuilder {
            buffer_size: 128 << 10,
            sync_on_close: true,
            file,
        }
    }

    /// Chooses whether to issue a sync operation when closing the file
    /// (default enabled). Disabling this is dangerous and in most cases may
    /// lead to data loss upon power failure.
    #[must_use = "The builder must be built to be useful"]
    pub fn with_sync_on_close_disabled(mut self, flush_disabled: bool) -> Self {
        self.sync_on_close = !flush_disabled;
        self
    }

    /// Define the buffer size that will be used by the [`StreamWriter`]
    ///
    /// [`StreamWriter`]: struct.StreamWriter.html
    #[must_use = "The builder must be built to be useful"]
    pub fn with_buffer_size(mut self, buffer_size: usize) -> Self {
        self.buffer_size = std::cmp::max(buffer_size, 1);
        self
    }

    /// Builds a [`StreamWriter`] with the properties defined by this
    /// [`StreamWriterBuilder`]
    ///
    /// [`StreamWriter`]: struct.StreamWriter.html
    /// [`StreamWriterBuilder`]: struct.StreamWriterBuilder.html
    pub fn build(self) -> StreamWriter {
        StreamWriter::new(self)
    }
}

impl StreamWriter {
    fn new(builder: StreamWriterBuilder) -> StreamWriter {
        StreamWriter {
            file: Some(builder.file),
            file_status: FileStatus::Open,
            sync_on_close: builder.sync_on_close,
            file_pos: 0,
            source: None,
            seek_source: None,
            buffer: Buffer::new(builder.buffer_size),
            reactor: Rc::downgrade(&crate::executor().reactor()),
        }
    }

    /// The error for a write, flush or seek once closing has begun. The
    /// writer's one source slot then holds the sync or close in flight,
    /// which only `close` knows how to take back, and the file may be gone.
    fn closed_error(&self) -> Option<io::Error> {
        (!matches!(self.file_status, FileStatus::Open))
            .then(|| io::Error::from_raw_os_error(libc::EBADF))
    }

    /// Takes back the buffer a finished write used, without the bytes the
    /// write took. A write that failed or that the kernel cut short leaves its
    /// unwritten bytes at the front of the buffer, to go out with the next
    /// write or flush instead of being silently dropped. A write that took
    /// nothing of a non-empty buffer is an error of its own, or retrying would
    /// never end.
    fn consume_flush_result(&mut self, source: Source) -> io::Result<()> {
        let result = source.result().unwrap();
        let IoBuffer::Buffered(mut buffer) = source.extract_buffer() else {
            unreachable!("expected vec buffer");
        };
        let written = match result {
            Ok(written) => written,
            Err(err) => {
                self.buffer.replace_buffer(buffer);
                return Err(err);
            }
        };
        if written == 0 && !buffer.is_empty() {
            self.buffer.replace_buffer(buffer);
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "the file took none of a buffered write",
            ));
        }
        self.file_pos += written as u64;
        buffer.drain(..written);
        self.buffer.replace_buffer(buffer);
        Ok(())
    }

    fn flush_write_buffer(&mut self, waker: &Waker) -> bool {
        assert!(self.source.is_none());
        let bytes = self.buffer.consumed_bytes();
        if !bytes.is_empty() {
            self.seek_source = None;
            let source = self.reactor.upgrade().unwrap().write_buffered(
                self.file.as_ref().unwrap().as_raw_fd(),
                bytes,
                self.file_pos,
            );
            source.add_waiter_single(waker);
            self.source = Some(source);
            true
        } else {
            false
        }
    }

    fn poll_sync(&mut self, cx: &Context<'_>) -> Poll<io::Result<()>> {
        if !self.sync_on_close {
            Poll::Ready(Ok(()))
        } else {
            match ready!(take_completed(&mut self.source, cx)) {
                None => {
                    let source = self
                        .reactor
                        .upgrade()
                        .unwrap()
                        .fdatasync(self.file.as_ref().unwrap().as_raw_fd());
                    source.add_waiter_single(cx.waker());
                    self.source = Some(source);
                    Poll::Pending
                }
                Some(source) => Poll::Ready(source.result().unwrap().map(|_| ())),
            }
        }
    }

    /// Gives up the file before submitting its close, so that nothing can
    /// close the descriptor again once the close is under way.
    fn poll_inner_close(&mut self, cx: &Context<'_>) -> Poll<io::Result<()>> {
        match ready!(take_completed(&mut self.source, cx)) {
            None => {
                let file = self.file.take().unwrap();
                let fd = file.as_raw_fd();
                let (last_fd, _) = file.discard();
                assert!(last_fd.is_some(), "Handling inner close for fd {fd} but it's still owned - fd reuse is a real risk");
                let source = self.reactor.upgrade().unwrap().close(fd);
                source.add_waiter_single(cx.waker());
                self.source = Some(source);
                Poll::Pending
            }
            Some(source) => Poll::Ready(source.result().unwrap().map(|_| ())),
        }
    }

    fn do_poll_flush(&mut self, cx: &Context<'_>) -> Poll<io::Result<()>> {
        match ready!(take_completed(&mut self.source, cx)) {
            None => match self.flush_write_buffer(cx.waker()) {
                true => Poll::Pending,
                false => Poll::Ready(Ok(())),
            },
            Some(source) => {
                if let Err(err) = self.consume_flush_result(source) {
                    return Poll::Ready(Err(err));
                }
                match self.flush_write_buffer(cx.waker()) {
                    true => Poll::Pending,
                    false => Poll::Ready(Ok(())),
                }
            }
        }
    }

    fn do_poll_close(&mut self, cx: &Context<'_>) -> Poll<io::Result<()>> {
        while self.file.is_some() || self.source.is_some() {
            match self.file_status {
                FileStatus::Open => {
                    let res = ready!(self.do_poll_flush(cx));
                    if res.is_err() {
                        return Poll::Ready(res);
                    }
                    self.file_status = FileStatus::Closing;
                    continue;
                }
                FileStatus::Closing => {
                    let res = ready!(self.poll_sync(cx));
                    if res.is_err() {
                        return Poll::Ready(res);
                    }
                    self.file_status = FileStatus::Closed;
                    continue;
                }
                FileStatus::Closed => {
                    return self.poll_inner_close(cx);
                }
            }
        }
        Poll::Ready(Ok(()))
    }
}

macro_rules! do_seek {
    ( $self:expr, $source:expr, $fileobj:expr, $cx:expr, $pos:expr, $current:expr ) => {{
        let target = match $pos {
            SeekFrom::Start(pos) => {
                $source = None;
                Some(pos)
            }
            SeekFrom::Current(delta) => {
                $source = None;
                $current.checked_add_signed(delta)
            }
            SeekFrom::End(delta) => match ready!(take_completed(&mut $source, $cx)) {
                None => {
                    let source = $self.reactor.upgrade().unwrap().statx($fileobj.as_raw_fd());
                    source.add_waiter_single($cx.waker());
                    $source = Some(source);
                    return Poll::Pending;
                }
                Some(source) => {
                    if let Some(Err(err)) = source.result() {
                        return Poll::Ready(Err(err));
                    }
                    let stype = source.extract_source_type();
                    let stat_buf: Statx = stype.try_into().unwrap();
                    stat_buf.stx_size.checked_add_signed(delta)
                }
            },
        };
        match target {
            Some(pos) => {
                $self.file_pos = pos;
                Poll::Ready(Ok(pos))
            }
            None => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a negative or overflowing position",
            ))),
        }
    }};
}

impl AsyncSeek for StreamReader {
    /// Seeks to `pos`. Any intervening read or non-`End` seek clears a
    /// pending `SeekFrom::End` `statx` operation; however, a back-to-back
    /// `SeekFrom::End` immediately after a cancelled `SeekFrom::End` reuses
    /// the in-flight `statx` because `AsyncSeek` carries no per-call state.
    fn poll_seek(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        pos: SeekFrom,
    ) -> Poll<io::Result<u64>> {
        let current = self.file_pos - self.buffer.remaining_unconsumed_bytes() as u64;
        let sought = do_seek!(self, self.seek_source, &self.file, cx, pos, current);
        if let Poll::Ready(Ok(_)) = sought {
            self.buffer.clear();
            self.io_source = None;
        }
        sought
    }
}

impl AsyncSeek for StreamWriter {
    /// Flushes buffered writes and seeks to `pos`. Any intervening write,
    /// flush, close, or non-`End` seek clears a pending `SeekFrom::End`
    /// `statx` operation; however, a back-to-back `SeekFrom::End` immediately
    /// after a cancelled `SeekFrom::End` reuses the in-flight `statx` because
    /// `AsyncSeek` carries no per-call state.
    fn poll_seek(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        pos: SeekFrom,
    ) -> Poll<io::Result<u64>> {
        if let Some(err) = self.closed_error() {
            return Poll::Ready(Err(err));
        }
        ready!(self.do_poll_flush(cx))?;
        let current = self.file_pos;
        do_seek!(
            self,
            self.seek_source,
            self.file.as_ref().unwrap(),
            cx,
            pos,
            current
        )
    }
}

impl AsyncRead for StreamReader {
    /// This is by far the most annoying thing about this interface:
    /// `read_exact` works well if we use the user-provided buffer directly,
    /// but `read_to_end` resets the buffer between calls.
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let buffer = ready!(self.as_mut().poll_fill_buf(cx))?;
        let bytes_read = std::cmp::min(buffer.len(), buf.len());
        buf[0..bytes_read].copy_from_slice(&buffer[0..bytes_read]);
        self.consume(bytes_read);
        Poll::Ready(Ok(bytes_read))
    }
}

impl AsyncBufRead for StreamReader {
    fn poll_fill_buf<'a>(
        mut self: Pin<&'a mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<&'a [u8]>> {
        self.seek_source = None;
        match ready!(take_completed_read(&mut self.io_source, cx)) {
            Some(source) => {
                let res = source.result().unwrap();
                match res {
                    Err(x) => Poll::Ready(Err(x)),
                    Ok(sz) => {
                        let old_pos = self.file_pos;
                        let new_pos = std::cmp::min(old_pos + sz as u64, self.max_pos);
                        let added_size = new_pos - old_pos;
                        self.file_pos += added_size;
                        self.buffer
                            .replenish_buffer(&source.buffer(), added_size as usize);
                        let this = self.project();
                        Poll::Ready(Ok(this.buffer.unconsumed_bytes()))
                    }
                }
            }
            None => {
                if self.buffer.remaining_unconsumed_bytes() > 0 || self.file_pos >= self.max_pos {
                    let this = self.project();
                    Poll::Ready(Ok(this.buffer.unconsumed_bytes()))
                } else {
                    let file_pos = self.file_pos;
                    let fd = self.file.as_raw_fd();
                    let source = self.reactor.upgrade().unwrap().read_buffered(
                        fd,
                        file_pos,
                        self.buffer.max_buffer_size,
                        self.file.file.scheduler.borrow().as_ref(),
                    );
                    source.add_waiter_single(cx.waker());
                    self.io_source = Some(source);
                    Poll::Pending
                }
            }
        }
    }

    fn consume(mut self: Pin<&mut Self>, amt: usize) {
        self.buffer.consume(amt);
    }
}

impl AsyncWrite for StreamWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Some(err) = self.closed_error() {
            return Poll::Ready(Err(err));
        }
        self.seek_source = None;
        if let Some(source) = ready!(take_completed(&mut self.source, cx)) {
            if let Err(x) = self.consume_flush_result(source) {
                return Poll::Ready(Err(x));
            }
        }

        if self.buffer.data.len() >= self.buffer.max_buffer_size {
            let x = self.flush_write_buffer(cx.waker());
            assert!(x);
            Poll::Pending
        } else {
            Poll::Ready(Ok(self.buffer.copy_from_buffer(buf)))
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(err) = self.closed_error() {
            return Poll::Ready(Err(err));
        }
        self.seek_source = None;
        self.do_poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.seek_source = None;
        self.do_poll_close(cx)
    }
}

impl AsyncRead for Stdin {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let buffer = ready!(self.as_mut().poll_fill_buf(cx))?;
        let bytes_read = std::cmp::min(buffer.len(), buf.len());
        buf[0..bytes_read].copy_from_slice(&buffer[0..bytes_read]);
        self.consume(bytes_read);
        Poll::Ready(Ok(bytes_read))
    }
}

impl AsyncBufRead for Stdin {
    fn poll_fill_buf<'a>(
        mut self: Pin<&'a mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<&'a [u8]>> {
        match ready!(take_completed_read(&mut self.source, cx)) {
            Some(source) => {
                let res = source.result().unwrap();
                match res {
                    Err(x) => Poll::Ready(Err(x)),
                    Ok(sz) => {
                        self.buffer.replenish_buffer(&source.buffer(), sz);
                        let this = self.project();
                        Poll::Ready(Ok(this.buffer.unconsumed_bytes()))
                    }
                }
            }
            None => {
                if self.buffer.remaining_unconsumed_bytes() > 0 {
                    let this = self.project();
                    Poll::Ready(Ok(this.buffer.unconsumed_bytes()))
                } else {
                    let source = self
                        .reactor
                        .upgrade()
                        .unwrap()
                        .read_buffered_at_cursor(libc::STDIN_FILENO, self.buffer.max_buffer_size);
                    source.add_waiter_single(cx.waker());
                    self.source = Some(source);
                    Poll::Pending
                }
            }
        }
    }

    fn consume(mut self: Pin<&mut Self>, amt: usize) {
        self.buffer.consume(amt);
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use rusty_fork::rusty_fork_test;

    rusty_fork_test! {
        /// A write the kernel cuts short, here at the process's file size
        /// limit, either gets its tail written or fails; it is not taken as
        /// complete. Forked, since the limit is per process.
        #[test]
        fn a_short_write_is_not_taken_as_complete() {
            use futures_lite::AsyncWriteExt;

            let dir = make_test_directories("short-buffered-write").remove(0);
            crate::test_utils::limit_file_size(64 << 10);
            test_executor!(async move {
                let path = dir.path.join("out");
                let mut writer =
                    StreamWriterBuilder::new(BufferedFile::create(&path).await.unwrap()).build();
                writer.write_all(&[1; 100 << 10]).await.unwrap();
                let err = writer
                    .flush()
                    .await
                    .expect_err("the bytes past the limit were reported as written");
                assert_eq!(err.raw_os_error(), Some(libc::EFBIG));
            });
        }

        /// Guards against `consume_flush_result` discarding buffered bytes when
        /// a write fails, so a subsequent flush or close neither loses data nor
        /// succeeds prematurely. Forked, since the file-size limit is per
        /// process.
        #[test]
        fn a_failed_flush_keeps_its_buffered_bytes_for_retry() {
            use futures_lite::AsyncWriteExt;

            let dir = make_test_directories("failed-buffered-write-retry").remove(0);
            let mut original = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            unsafe {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut original), 0);
                let soft = libc::rlimit {
                    rlim_cur: 64 << 10,
                    rlim_max: original.rlim_max,
                };
                assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &soft), 0);
            }
            test_executor!(async move {
                let path = dir.path.join("out");
                let data: Vec<u8> = (0..(100 << 10)).map(|i| (i % 251) as u8).collect();
                let mut writer =
                    StreamWriterBuilder::new(BufferedFile::create(&path).await.unwrap()).build();
                writer.write_all(&data).await.unwrap();

                let err = writer.flush().await.expect_err("first flush exceeded limit");
                assert_eq!(err.raw_os_error(), Some(libc::EFBIG));

                let err = writer
                    .flush()
                    .await
                    .expect_err("unflushed tail was silently dropped after first error");
                assert_eq!(err.raw_os_error(), Some(libc::EFBIG));

                assert_eq!(
                    unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &original) },
                    0
                );
                writer.flush().await.unwrap();
                writer.close().await.unwrap();
                assert_eq!(std::fs::read(&path).unwrap(), data);
            });
        }

        /// Stdin redirected from a regular file reads it through to the end,
        /// starting where the descriptor's offset already is. Forked, since it
        /// replaces the process's standard input.
        #[test]
        fn stdin_from_a_file_reads_on_from_the_current_offset() {
            use futures_lite::AsyncReadExt;
            use std::{io::Seek, os::fd::AsRawFd};

            let dir = make_test_directories("stdin-from-a-file").remove(0);
            let path = dir.path.join("input");
            let contents: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
            std::fs::write(&path, &contents).unwrap();
            let mut file = std::fs::File::open(&path).unwrap();
            file.seek(std::io::SeekFrom::Start(10)).unwrap();
            assert_eq!(unsafe { libc::dup2(file.as_raw_fd(), libc::STDIN_FILENO) }, 0);

            test_executor!(async move {
                let mut read = Vec::new();
                crate::timer::timeout(Duration::from_secs(5), async {
                    stdin().read_to_end(&mut read).await.map_err(Into::into)
                })
                .await
                .expect("stdin never reached the end of the file");
                assert_eq!(read, contents[10..]);
            });
        }
    }

    /// Guards against a cancelled `close()` leaving the writer to close its
    /// descriptor a second time, after another file has reused the number.
    #[test]
    fn a_cancelled_close_does_not_close_a_reused_fd() {
        let dir = make_test_directories("cancelled-close-reused-fd").remove(0);
        test_executor!(async move {
            let other = dir.path.join("other");
            std::fs::write(&other, b"other").unwrap();
            let mut writer =
                StreamWriterBuilder::new(BufferedFile::create(dir.path.join("out")).await.unwrap())
                    .with_sync_on_close_disabled(true)
                    .build();
            {
                let close = writer.close();
                futures_lite::pin!(close);
                assert!(futures_lite::future::poll_once(&mut close).await.is_none());
            }
            crate::timer::sleep(Duration::from_millis(20)).await;
            let other = BufferedFile::open(&other).await.unwrap();
            drop(writer);
            crate::timer::sleep(Duration::from_millis(20)).await;
            assert!(
                other.read_at(0, 5).await.is_ok(),
                "dropping the writer closed another file's descriptor"
            );
        });
    }

    /// A duplicate of `file` near the top of the process's descriptor limit,
    /// for a test that closes a descriptor out from under its owner and
    /// expects the owner's close to fail. The kernel gives out the lowest
    /// free number, so no other test's open takes this one in the meantime.
    fn a_descriptor_nobody_else_gets(file: std::fs::File) -> std::os::fd::RawFd {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        let top = limit.rlim_cur.min(1 << 20) as libc::c_int;
        let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, top - 32) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        fd
    }

    /// Guards against `close()` returning before reading the result of the
    /// close it submitted.
    #[test]
    fn close_reports_the_result_of_the_close_itself() {
        let dir = make_test_directories("close-reports-close-result").remove(0);
        test_executor!(async move {
            let fd =
                a_descriptor_nobody_else_gets(std::fs::File::create(dir.path.join("out")).unwrap());
            let file = unsafe { <BufferedFile as std::os::fd::FromRawFd>::from_raw_fd(fd) };
            let mut writer = StreamWriterBuilder::new(file)
                .with_sync_on_close_disabled(true)
                .build();
            let close = writer.close();
            futures_lite::pin!(close);
            assert!(futures_lite::future::poll_once(&mut close).await.is_none());
            assert_eq!(unsafe { libc::close(fd) }, 0);
            crate::timer::sleep(Duration::from_millis(20)).await;
            let closed = close.await;
            assert_eq!(
                closed.map_err(|e| e.raw_os_error()),
                Err(Some(libc::EBADF)),
                "the failed close went unreported"
            );
        });
    }

    #[test]
    fn small_writes_are_batched() {
        let dir = make_test_directories("small-writes-batched").remove(0);
        test_executor!(async move {
            let path = dir.path.join("out");
            let mut writer = StreamWriterBuilder::new(BufferedFile::create(&path).await.unwrap())
                .with_buffer_size(4096)
                .build();
            let before = crate::executor()
                .io_stats()
                .all_rings()
                .file_buffered_writes()
                .0;
            let data: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
            for byte in &data {
                writer.write_all(std::slice::from_ref(byte)).await.unwrap();
            }
            writer.close().await.unwrap();
            let writes = crate::executor()
                .io_stats()
                .all_rings()
                .file_buffered_writes()
                .0
                - before;
            assert_eq!(writes, 3);
            assert_eq!(std::fs::read(&path).unwrap(), data);
        });
    }

    /// A close cancelled while its sync is in flight leaves the writer
    /// closing: writes and flushes are refused, not fed the sync's result,
    /// and a second close finishes the job.
    #[test]
    fn a_writer_whose_close_was_cancelled_refuses_writes() {
        let dir = make_test_directories("writer-cancelled-close").remove(0);
        test_executor!(async move {
            let path = dir.path.join("out");
            let mut writer =
                StreamWriterBuilder::new(BufferedFile::create(&path).await.unwrap()).build();
            assert!(futures_lite::future::poll_once(writer.close())
                .await
                .is_none());
            writer
                .write(b"x")
                .await
                .expect_err("a write after a cancelled close");
            writer
                .flush()
                .await
                .expect_err("a flush after a cancelled close");
            writer.close().await.unwrap();
        });
    }

    /// Once closed, a writer refuses writes rather than buffering bytes that
    /// can never reach the file.
    #[test]
    fn a_closed_writer_refuses_writes() {
        let dir = make_test_directories("writer-closed").remove(0);
        test_executor!(async move {
            let path = dir.path.join("out");
            let mut writer =
                StreamWriterBuilder::new(BufferedFile::create(&path).await.unwrap()).build();
            writer.write_all(b"abc").await.unwrap();
            writer.close().await.unwrap();
            writer.write(b"x").await.expect_err("a write after close");
            writer.flush().await.expect_err("a flush after close");
            assert_eq!(std::fs::read(&path).unwrap(), b"abc");
        });
    }

    #[test]
    fn close_reports_a_failed_sync() {
        test_executor!(async move {
            let file = crate::io::OpenOptions::new()
                .write(true)
                .buffered_open("/dev/null")
                .await
                .unwrap();
            let mut writer = StreamWriterBuilder::new(file).build();
            writer.write_all(b"abc").await.unwrap();
            let err = writer.close().await.unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        });
    }

    #[test]
    fn seeking_a_reader_reads_from_the_new_position() {
        let dir = make_test_directories("seek-reader").remove(0);
        test_executor!(async move {
            let path = dir.path.join("f");
            let byte = |pos: u64| (pos % 251) as u8;
            std::fs::write(&path, (0..8192).map(byte).collect::<Vec<_>>()).unwrap();
            let mut reader =
                StreamReaderBuilder::new(BufferedFile::open(&path).await.unwrap()).build();
            let mut b = [0u8; 1];

            reader.read_exact(&mut [0u8; 10]).await.unwrap();
            assert_eq!(reader.seek(SeekFrom::Current(0)).await.unwrap(), 10);
            assert_eq!(reader.seek(SeekFrom::Current(-5)).await.unwrap(), 5);
            reader.read_exact(&mut b).await.unwrap();
            assert_eq!(b[0], byte(5));

            assert_eq!(reader.seek(SeekFrom::Start(1000)).await.unwrap(), 1000);
            reader.read_exact(&mut b).await.unwrap();
            assert_eq!(b[0], byte(1000));

            assert_eq!(reader.seek(SeekFrom::End(-1)).await.unwrap(), 8191);
            reader.read_exact(&mut b).await.unwrap();
            assert_eq!(b[0], byte(8191));

            let err = reader.seek(SeekFrom::Current(-10_000)).await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            reader.close().await.unwrap();
        });
    }

    #[test]
    fn reading_past_the_end_position_is_end_of_file() {
        let dir = make_test_directories("read-past-end").remove(0);
        test_executor!(async move {
            let path = dir.path.join("f");
            std::fs::write(&path, [7u8; 4096]).unwrap();
            let mut rest = Vec::new();

            let mut reader = StreamReaderBuilder::new(BufferedFile::open(&path).await.unwrap())
                .with_end_pos(10)
                .build();
            reader.seek(SeekFrom::Start(100)).await.unwrap();
            assert_eq!(reader.read_to_end(&mut rest).await.unwrap(), 0);
            reader.close().await.unwrap();

            let mut reader = StreamReaderBuilder::new(BufferedFile::open(&path).await.unwrap())
                .with_start_pos(100)
                .with_end_pos(10)
                .build();
            assert_eq!(reader.read_to_end(&mut rest).await.unwrap(), 0);
            reader.close().await.unwrap();
        });
    }

    #[test]
    fn seeking_a_writer_keeps_what_was_written_before() {
        let dir = make_test_directories("seek-writer").remove(0);
        test_executor!(async move {
            let path = dir.path.join("f");
            let mut writer =
                StreamWriterBuilder::new(BufferedFile::create(&path).await.unwrap()).build();
            writer.write_all(b"abc").await.unwrap();
            assert_eq!(writer.seek(SeekFrom::Start(100)).await.unwrap(), 100);
            writer.write_all(b"xyz").await.unwrap();
            assert_eq!(writer.seek(SeekFrom::End(0)).await.unwrap(), 103);
            writer.close().await.unwrap();
            let data = std::fs::read(&path).unwrap();
            assert_eq!(data.len(), 103);
            assert_eq!(&data[..3], b"abc");
            assert_eq!(&data[100..], b"xyz");
        });
    }

    /// Guards against a cancelled `SeekFrom::End` leaving a stale `statx`
    /// source behind on `StreamWriter` so a later `SeekFrom::End` after more
    /// writes sees the old file size.
    #[test]
    fn a_cancelled_seek_end_on_writer_is_cleared_by_subsequent_ops() {
        let dir = make_test_directories("cancelled-seek-end-writer").remove(0);
        test_executor!(async move {
            let path = dir.path.join("f");
            let mut writer =
                StreamWriterBuilder::new(BufferedFile::create(&path).await.unwrap()).build();
            writer.write_all(&[1u8; 10]).await.unwrap();
            writer.flush().await.unwrap();

            {
                let mut seek = writer.seek(SeekFrom::End(0));
                assert!(futures::poll!(&mut seek).is_pending());
            }
            while writer.seek_source.as_ref().unwrap().result().is_none() {
                crate::timer::sleep(Duration::from_millis(1)).await;
            }

            writer.write_all(&[2u8; 50]).await.unwrap();
            writer.flush().await.unwrap();
            assert_eq!(writer.seek(SeekFrom::End(0)).await.unwrap(), 60);

            {
                let mut seek = writer.seek(SeekFrom::End(0));
                assert!(futures::poll!(&mut seek).is_pending());
            }
            assert_eq!(writer.seek(SeekFrom::Start(0)).await.unwrap(), 0);
            assert!(writer.seek_source.is_none());

            writer.close().await.unwrap();
        });
    }

    /// Guards against a cancelled `SeekFrom::End` leaving a stale `statx`
    /// source behind on `StreamReader` across non-`End` seeks or reads.
    #[test]
    fn a_cancelled_seek_end_on_reader_is_cleared_by_subsequent_ops() {
        let dir = make_test_directories("cancelled-seek-end-reader").remove(0);
        test_executor!(async move {
            let path = dir.path.join("f");
            std::fs::write(&path, [1u8; 10]).unwrap();
            let mut reader =
                StreamReaderBuilder::new(BufferedFile::open(&path).await.unwrap()).build();

            {
                let mut seek = reader.seek(SeekFrom::End(0));
                assert!(futures::poll!(&mut seek).is_pending());
            }
            while reader.seek_source.as_ref().unwrap().result().is_none() {
                crate::timer::sleep(Duration::from_millis(1)).await;
            }

            std::fs::write(&path, [2u8; 60]).unwrap();
            let mut b = [0u8; 1];
            reader.read_exact(&mut b).await.unwrap();
            assert_eq!(reader.seek(SeekFrom::End(0)).await.unwrap(), 60);

            {
                let mut seek = reader.seek(SeekFrom::End(0));
                assert!(futures::poll!(&mut seek).is_pending());
            }
            assert_eq!(reader.seek(SeekFrom::Start(0)).await.unwrap(), 0);
            assert!(reader.seek_source.is_none());

            reader.close().await.unwrap();
        });
    }

    #[test]
    fn polling_before_the_io_completes_waits_for_it() {
        let dir = make_test_directories("poll-before-completion").remove(0);
        test_executor!(async move {
            let path = dir.path.join("f");
            std::fs::write(&path, (0..8192u32).map(|i| i as u8).collect::<Vec<_>>()).unwrap();

            let mut reader =
                StreamReaderBuilder::new(BufferedFile::open(&path).await.unwrap()).build();
            let mut buf = [0u8; 16];
            let mut read = reader.read(&mut buf);
            assert!(futures::poll!(&mut read).is_pending());
            assert!(futures::poll!(&mut read).is_pending());
            assert_eq!(read.await.unwrap(), 16);
            assert_eq!(buf[15], 15);

            let mut end = reader.seek(SeekFrom::End(0));
            assert!(futures::poll!(&mut end).is_pending());
            assert!(futures::poll!(&mut end).is_pending());
            assert_eq!(end.await.unwrap(), 8192);
            reader.close().await.unwrap();

            let out = dir.path.join("out");
            let mut writer =
                StreamWriterBuilder::new(BufferedFile::create(&out).await.unwrap()).build();
            writer.write_all(b"abc").await.unwrap();
            let mut flush = writer.flush();
            assert!(futures::poll!(&mut flush).is_pending());
            assert!(futures::poll!(&mut flush).is_pending());
            flush.await.unwrap();
            let mut close = writer.close();
            assert!(futures::poll!(&mut close).is_pending());
            assert!(futures::poll!(&mut close).is_pending());
            close.await.unwrap();
            assert_eq!(std::fs::read(&out).unwrap(), b"abc");
        });
    }
    use crate::{test_utils::make_test_directories, GlommioError};
    use futures_lite::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, StreamExt};
    use std::{io::ErrorKind, time::Duration};

    macro_rules! read_test {
        ( $name:ident, $dir:ident, $kind:ident, $file:ident, $file_size:ident: $size:tt, $code:block) => {
            #[test]
            fn $name() {
                for dir in make_test_directories(stringify!($name)) {
                    let $dir = dir.path.clone();
                    let $kind = dir.kind;
                    test_executor!(async move {
                        let filename = $dir.join("testfile");
                        let new_file = BufferedFile::create(&filename)
                            .await
                            .expect("failed to create file");
                        if $size > 0 {
                            let mut buf = Vec::new();
                            #[allow(clippy::reversed_empty_ranges)]
                            for v in 0..$size {
                                buf.push(v as u8);
                            }
                            new_file.write_at(buf, 0).await.unwrap();
                        }
                        new_file.close().await.unwrap();
                        let $file = BufferedFile::open(&filename).await.unwrap();
                        let $file_size = $size;
                        $code
                    });
                }
            }
        };
    }

    macro_rules! write_test {
        ( $name:ident, $dir:ident, $kind:ident, $file:ident, $code:block) => {
            #[test]
            fn $name() {
                for dir in make_test_directories(stringify!($name)) {
                    let $dir = dir.path.clone();
                    let $kind = dir.kind;
                    test_executor!(async move {
                        let filename = $dir.join("testfile");
                        let $file = BufferedFile::create(&filename).await.unwrap();
                        $code
                    });
                }
            }
        };
    }

    macro_rules! check_contents {
        ( $buf:expr, $start:expr ) => {
            for (idx, i) in $buf.iter().enumerate() {
                assert_eq!(*i, ($start + (idx as u64)) as u8);
            }
        };
    }

    read_test!(read_exact_empty_file, path, _k, file, _file_size: 0, {
        let mut reader = StreamReaderBuilder::new(file).build();


        let mut buf = [0u8; 128];
        match reader.read_exact(&mut buf).await {
            Err(x) => match x.kind() {
                ErrorKind::UnexpectedEof => {},
                _ => panic!("unexpected error"),
            }
            _ => panic!("unexpected success"),
        }
        reader.close().await.unwrap();
    });

    read_test!(read_exact_part_of_file, path, _k, file, _file_size: 4096, {
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = [0u8; 128];
        reader.read_exact(&mut buf).await.unwrap();
        check_contents!(buf, 0);

        reader.close().await.unwrap();
    });

    read_test!(seek_start_and_read_exact, path, _k, file, _file_size: 4096, {
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = [0u8; 128];
        reader.seek(SeekFrom::Start(10)).await.unwrap();
        reader.read_exact(&mut buf).await.unwrap();
        check_contents!(buf, 10);

        reader.close().await.unwrap();
    });

    read_test!(seek_end_and_read_exact, path, _k, file, _file_size: 4096, {
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = [0u8; 96];
        reader.seek(SeekFrom::End(-96)).await.unwrap();
        reader.read_exact(&mut buf).await.unwrap();
        check_contents!(buf, 4000);

        reader.close().await.unwrap();
    });

    read_test!(read_to_end_from_start, path, _k, file, file_size: 4096, {
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = Vec::new();
        let x = reader.read_to_end(&mut buf).await.unwrap();
        assert_eq!(x, file_size);
        check_contents!(buf, 0);
        reader.close().await.unwrap();
    });

    read_test!(read_slice, path, _k, file, _file_size: 4096, {
        let mut reader = StreamReaderBuilder::new(file)
            .with_start_pos(2)
            .with_end_pos(12)
            .build();

        let mut buf = Vec::new();
        let x = reader.read_to_end(&mut buf).await.unwrap();
        assert_eq!(x, 10);
        check_contents!(buf, 2);
        reader.close().await.unwrap();
    });

    read_test!(read_to_end_after_seek, path, _k, file, _file_size: 4096, {
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = Vec::new();
        reader.seek(SeekFrom::Start(4000)).await.unwrap();
        let x = reader.read_to_end(&mut buf).await.unwrap();
        assert_eq!(x, 96);
        check_contents!(buf, 4000);
        reader.close().await.unwrap();
    });

    read_test!(read_until_empty_file, path, _k, file, _file_size: 0, {
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = Vec::new();
        let x = reader.read_until(0xA, &mut buf).await.unwrap();
        assert_eq!(x, 0, "remember the extra 0");
        reader.close().await.unwrap();
    });

    read_test!(read_until, path, _k, file, _file_size: 8192, {
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = Vec::new();
        let x = reader.read_until(0xA, &mut buf).await.unwrap();
        assert_eq!(x, 0xB, "remember the extra 0");
        for _ in 0..16 {
            let x = reader.read_until(0xA, &mut buf).await.unwrap();
            assert_eq!(x, 256, "the extra 0");
        }
        reader.close().await.unwrap();
    });

    read_test!(read_until_eof, path, _k, file, file_size: 32, {
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = Vec::new();
        let x = reader.read_until(255, &mut buf).await.unwrap();
        assert_eq!(x, file_size);
        reader.close().await.unwrap();
    });

    read_test!(read_line, path, _k, file, _file_size: 8192, {
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = String::new();
        let x = reader.read_line(&mut buf).await.unwrap();
        assert_eq!(x, 0xB, "remember the extra 0");
        reader.close().await.unwrap();
    });

    write_test!(lines, path, _k, file, {
        let mut writer = StreamWriterBuilder::new(file).build();

        writer.write_all(b"123\n123\n123\n").await.unwrap();
        writer.close().await.unwrap();

        let filename = path.join("testfile");
        let file = BufferedFile::open(&filename).await.unwrap();
        let reader = StreamReaderBuilder::new(file).build();

        let mut lines = reader.lines();

        let mut found = 0;
        while let Some(line) = lines.next().await {
            assert_eq!(line.unwrap(), "123");
            found += 1;
        }
        assert_eq!(found, 3)
    });

    read_test!(split, path, _k, file, file_size: 4096, {
        let reader = StreamReaderBuilder::new(file).build();

        let split : Vec<Vec<u8>> = reader.split(255).try_collect().await.unwrap();
        assert_eq!(split.len(), file_size / 256);
        for line in split.iter() {
            assert_eq!(line.len(), 255);
        }
    });

    read_test!(mix_and_match_apis, path, _k, file, _file_size: 4096, {
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = Vec::new();
        let x = reader.read_until(0xA, &mut buf).await.unwrap();
        assert_eq!(x, 0xB);
        let mut buf = [0u8; 10];
        reader.read_exact(&mut buf).await.unwrap();
        check_contents!(buf, 0xB);
        reader.close().await.unwrap();
    });

    write_test!(write_simple, path, _k, file, {
        let mut writer = StreamWriterBuilder::new(file).build();

        writer.write_all(&[0, 1, 2, 3, 4]).await.unwrap();
        writer.close().await.unwrap();
        let filename = path.join("testfile");
        let file = BufferedFile::open(&filename).await.unwrap();
        assert_eq!(file.file_size().await.unwrap(), 5);
        file.close().await.unwrap();
    });

    write_test!(seek_and_write, path, _k, file, {
        let mut writer = StreamWriterBuilder::new(file).build();

        writer.seek(SeekFrom::Start(10)).await.unwrap();
        writer.write_all(&[0, 1, 2, 3, 4]).await.unwrap();
        writer.close().await.unwrap();
        let filename = path.join("testfile");
        let file = BufferedFile::open(&filename).await.unwrap();
        assert_eq!(file.file_size().await.unwrap(), 15);

        let mut reader = StreamReaderBuilder::new(file).build();
        let mut buf = [0u8; 15];
        reader.read_exact(&mut buf).await.unwrap();
        check_contents!(&buf[10..], 0);
        for i in buf[..10].iter() {
            assert_eq!(*i, 0);
        }
        reader.close().await.unwrap();
    });

    write_test!(nop_seek_write, path, _k, file, {
        let mut writer = StreamWriterBuilder::new(file).build();

        writer.write_all(&[0, 1, 2, 3, 4]).await.unwrap();
        writer.seek(SeekFrom::End(0)).await.unwrap();
        writer.write_all(&[5, 6, 7, 8, 9]).await.unwrap();
        writer.close().await.unwrap();

        let filename = path.join("testfile");
        let file = BufferedFile::open(&filename).await.unwrap();
        assert_eq!(file.file_size().await.unwrap(), 10);

        let mut reader = StreamReaderBuilder::new(file).build();
        let mut buf = [0u8; 10];
        reader.read_exact(&mut buf).await.unwrap();
        check_contents!(buf, 0);
        reader.close().await.unwrap();
    });

    write_test!(write_and_flush, path, _k, file, {
        let mut writer = StreamWriterBuilder::new(file).build();

        writer.write_all(&[0, 1, 2, 3, 4]).await.unwrap();
        writer.flush().await.unwrap();
        let filename = path.join("testfile");
        let file = BufferedFile::open(&filename).await.unwrap();
        let mut reader = StreamReaderBuilder::new(file).build();

        let mut buf = Vec::new();
        let x = reader.read_to_end(&mut buf).await.unwrap();
        assert_eq!(x, 5);
        check_contents!(buf, 0);

        reader.close().await.unwrap();
        writer.close().await.unwrap();
    });

    #[test]
    fn test_stream_reader_fuse() {
        for dir in make_test_directories("test_stream_reader_fuse") {
            let path = dir.path.clone();
            test_executor!(async move {
                let filename = path.join("testfile");
                let new_file = BufferedFile::create(&filename).await.unwrap();
                new_file.write_at(vec![1, 2, 3, 4, 5], 0).await.unwrap();
                new_file.close().await.unwrap();

                let file = BufferedFile::open(&filename).await.unwrap();
                let reader = StreamReaderBuilder::new(file).build();
                let mut si = futures_lite::StreamExt::fuse(reader.lines());
                let result = crate::timer::timeout(Duration::from_millis(100), async move {
                    si.next().await.ok_or_else(|| {
                        GlommioError::IoError(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "stream closed",
                        ))
                    })
                })
                .await;
                assert!(result.is_ok());
            });
        }
    }
}
