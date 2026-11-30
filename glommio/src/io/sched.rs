use crate::{
    io::glommio_file::Identity,
    sys::{IoBuffer, Source},
    IoRequirements, TaskQueueHandle,
};
use intrusive_collections::{intrusive_adapter, Bound, KeyAdapter, RBTree, RBTreeLink};
use std::{
    cell::{Cell, Ref, RefCell},
    io,
    num::NonZeroU32,
    ops::Range,
    rc::{Rc, Weak},
    task::{Context, Poll, Waker},
};

#[derive(Debug)]
pub(crate) struct IoScheduler {
    /// I/O Requirements of the task currently executing.
    current_requirements: Cell<IoRequirements>,

    file_schedulers: RefCell<RBTree<FileSchedulerAdapter>>,
}

impl IoScheduler {
    pub(crate) fn new() -> IoScheduler {
        IoScheduler {
            current_requirements: Cell::new(Default::default()),
            file_schedulers: RefCell::new(Default::default()),
        }
    }

    pub(crate) fn requirements(&self) -> IoRequirements {
        self.current_requirements.get()
    }

    pub(crate) fn inform_requirements(&self, req: IoRequirements) {
        self.current_requirements.set(req);
    }

    pub(super) fn get_file_scheduler(self: &Rc<Self>, identity: Identity) -> FileScheduler {
        let mut borrow = self.file_schedulers.borrow_mut();
        let file = if let Some(file) = borrow.find(&identity).clone_pointer() {
            file
        } else {
            let file_sched = Rc::new(FileSchedulerInner {
                link: RBTreeLink::new(),
                identity,
                sources: RefCell::new(Default::default()),
                longest: Cell::new(0),
            });
            borrow.insert(file_sched.clone());
            file_sched
        };

        FileScheduler {
            inner: file,
            io_scheduler: Rc::downgrade(self),
        }
    }

    fn remove_file(&self, file: &FileScheduler) {
        unsafe {
            self.file_schedulers
                .borrow_mut()
                .cursor_mut_from_ptr(file.inner.as_ref())
                .remove()
        };
    }
}

#[derive(Debug)]
struct FileSchedulerInner {
    link: RBTreeLink,
    identity: Identity,
    sources: RefCell<RBTree<ScheduledSourceAdapter>>,
    /// The longest range ever scheduled, which bounds how far before a
    /// request a source covering it can start.
    longest: Cell<u64>,
}

intrusive_adapter!(FileSchedulerAdapter = Rc<FileSchedulerInner>: FileSchedulerInner { link => RBTreeLink });
impl<'a> KeyAdapter<'a> for FileSchedulerAdapter {
    type Key = Identity;
    fn get_key(&self, s: &'a FileSchedulerInner) -> Self::Key {
        s.identity
    }
}

impl FileSchedulerInner {
    fn remove_source(&self, source: &ScheduledSource) {
        unsafe {
            self.sources
                .borrow_mut()
                .cursor_mut_from_ptr(source.inner.as_ref())
                .remove()
        };
    }
}

#[derive(Debug, Clone)]
pub(crate) struct FileScheduler {
    inner: Rc<FileSchedulerInner>,
    io_scheduler: Weak<IoScheduler>,
}

impl Drop for FileScheduler {
    /// The scheduler owns one `Rc` to this `FileScheduler`, so if the count is
    /// two or less, then we can remove this file scheduler.
    fn drop(&mut self) {
        if Rc::strong_count(&self.inner) <= 2 {
            if let Some(io_sched) = self.io_scheduler.upgrade() {
                io_sched.remove_file(self)
            }
        }
    }
}

impl FileScheduler {
    /// Finds a scheduled read covering `data_range` to share. A read that has
    /// already failed is passed over, so the caller issues its own and retries.
    ///
    /// The share is counted as a reuse to the `sharer` task queue, if one is
    /// given, once the consumer sees its result.
    pub(crate) fn consume_scheduled(
        &self,
        data_range: Range<u64>,
        sharer: Option<TaskQueueHandle>,
    ) -> Option<ScheduledSource> {
        let sources = self.inner.sources.borrow();
        let earliest = data_range.end.saturating_sub(self.inner.longest.get());
        let mut cursor = sources.upper_bound(Bound::Included(&data_range.start));
        let covering = loop {
            match cursor.get() {
                Some(x) if x.data_range.start >= earliest => {
                    if x.data_range.end >= data_range.end && !x.source.has_failed() {
                        break cursor.clone_pointer();
                    }
                    cursor.move_prev();
                }
                _ => break None,
            }
        };

        let sched_source = covering?;
        let offset_start = data_range.start - sched_source.data_range.start;
        Some(ScheduledSource {
            inner: sched_source,
            file: Rc::downgrade(&self.inner),
            offseted_range: offset_start..offset_start + (data_range.end - data_range.start),
            uncounted_sharer: Cell::new(sharer.and_then(|queue| {
                NonZeroU32::new(u32::try_from(queue.index()).ok()?.checked_add(1)?)
            })),
        })
    }

    pub(crate) fn schedule(&self, source: Source, data_range: Range<u64>) -> ScheduledSource {
        let scheduled = Rc::new(ScheduledSourceInner {
            source,
            link: Default::default(),
            data_range: data_range.clone(),
        });
        self.inner.longest.set(
            self.inner
                .longest
                .get()
                .max(data_range.end - data_range.start),
        );
        self.inner.sources.borrow_mut().insert(scheduled.clone());
        ScheduledSource {
            inner: scheduled,
            file: Rc::downgrade(&self.inner),
            offseted_range: 0..data_range.end - data_range.start,
            uncounted_sharer: Cell::new(None),
        }
    }
}

#[derive(Debug)]
struct ScheduledSourceInner {
    source: Source,
    link: RBTreeLink,
    data_range: Range<u64>,
}

intrusive_adapter!(ScheduledSourceAdapter = Rc<ScheduledSourceInner>: ScheduledSourceInner { link => RBTreeLink });
impl<'a> KeyAdapter<'a> for ScheduledSourceAdapter {
    type Key = u64;
    fn get_key(&self, s: &'a ScheduledSourceInner) -> Self::Key {
        s.data_range.start
    }
}

#[derive(Debug)]
pub struct ScheduledSource {
    inner: Rc<ScheduledSourceInner>,
    file: Weak<FileSchedulerInner>,
    offseted_range: Range<u64>,
    /// The task queue that shares a read another consumer started, until the
    /// share is counted as a reuse. It is kept as the queue's index plus one,
    /// in four bytes, so that the handle is no larger than a flag makes it.
    uncounted_sharer: Cell<Option<NonZeroU32>>,
}

impl Clone for ScheduledSource {
    /// The clone is the same consumer, so it is never counted as a reuse.
    fn clone(&self) -> Self {
        ScheduledSource {
            inner: self.inner.clone(),
            file: self.file.clone(),
            offseted_range: self.offseted_range.clone(),
            uncounted_sharer: Cell::new(None),
        }
    }
}

impl ScheduledSource {
    pub(crate) fn new_raw(source: Source, data_range: Range<u64>) -> ScheduledSource {
        ScheduledSource {
            inner: Rc::new(ScheduledSourceInner {
                source,
                link: Default::default(),
                data_range: data_range.clone(),
            }),
            file: Default::default(),
            offseted_range: 0..data_range.end - data_range.start,
            uncounted_sharer: Cell::new(None),
        }
    }

    /// Returns the result of the read, if it has completed.
    ///
    /// The first result a consumer sharing another's read sees is counted as
    /// a reuse: to the task queue that asked for the read, and for the bytes
    /// in its own range, which is the aligned range it would otherwise have
    /// read itself.
    pub(crate) fn result(&self) -> Option<io::Result<usize>> {
        let sharer = self.uncounted_sharer.get();
        let taken_by = sharer.map(|sharer| sharer.get() as usize - 1);
        let result = self.inner.source.result_taken_by(taken_by)?;
        self.uncounted_sharer.set(None);
        if let (Some(sharer), Ok(read)) = (sharer, &result) {
            crate::executor().reactor().sys.count_reused_read(
                &self.inner.source,
                sharer.get() as usize - 1,
                &Ok(self.bytes_in_range(*read)),
            );
        }
        Some(result)
    }

    pub(crate) fn poll_collect_rw(&self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        match self.result() {
            Some(result) => Poll::Ready(result),
            None => {
                self.inner.source.add_waiter_many(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    pub(crate) async fn collect_rw(&self) -> io::Result<usize> {
        std::future::poll_fn(|cx| self.poll_collect_rw(cx)).await
    }

    pub(crate) fn has_failed(&self) -> bool {
        self.inner.source.has_failed()
    }

    pub(crate) fn add_waiter_single(&self, waker: &Waker) {
        self.inner.source.add_waiter_single(waker)
    }

    pub(crate) fn add_waiter_unique(&self, waker: &Waker) {
        self.inner.source.add_waiter_unique(waker)
    }

    pub(crate) fn add_waiter_many(&self, waker: Waker) {
        self.inner.source.add_waiter_many(waker)
    }

    pub(crate) fn buffer(&self) -> Ref<'_, IoBuffer> {
        self.inner.source.buffer()
    }

    /// How many of the `read` bytes the underlying read returned lie in this
    /// source's range, which a reused source starts partway into.
    pub(crate) fn bytes_in_range(&self, read: usize) -> usize {
        let start = self.offseted_range.start as usize;
        let len = (self.offseted_range.end - self.offseted_range.start) as usize;
        read.saturating_sub(start).min(len)
    }

    pub(crate) unsafe fn as_bytes(&self) -> &[u8] {
        std::slice::from_raw_parts(
            self.inner
                .source
                .buffer()
                .as_ptr()
                .add(self.offseted_range.start as usize),
            (self.offseted_range.end - self.offseted_range.start) as usize,
        )
    }
}

impl Drop for ScheduledSource {
    /// The file scheduler owns one `Rc` to this `ScheduledSource`, so if the
    /// count is two or less, then we can remove this source.
    fn drop(&mut self) {
        if Rc::strong_count(&self.inner) <= 2 {
            if let Some(file) = self.file.upgrade() {
                file.remove_source(self)
            }
        }
    }
}

#[cfg(test)]
#[macro_use]
pub(crate) mod test {
    use super::*;
    use crate::{
        io::{DmaFile, OpenOptions, ReadResult},
        sys::SourceType,
        test_utils::make_test_directories,
    };
    use futures::join;
    use std::rc::Rc;

    macro_rules! dma_file_test {
        ( $name:ident, $dir:ident, $kind:ident, $code:block) => {
            #[test]
            fn $name() {
                for dir in make_test_directories(&format!("dma-{}", stringify!($name))) {
                    let $dir = dir.path.clone();
                    let $kind = dir.kind;
                    test_executor!(async move { $code });
                }
            }
        };
    }

    #[test]
    fn file_sched_lifetime() {
        let sched = Rc::new(IoScheduler::new());

        let file_sched1 = sched.get_file_scheduler((0, 1));
        let file_sched2 = sched.get_file_scheduler((0, 1));
        assert!(Rc::ptr_eq(&file_sched1.inner, &file_sched2.inner));

        assert_eq!(sched.file_schedulers.borrow().iter().count(), 1);
        drop(file_sched2);
        assert_eq!(sched.file_schedulers.borrow().iter().count(), 1);
        drop(file_sched1);
        assert_eq!(sched.file_schedulers.borrow().iter().count(), 0);
    }

    #[test]
    fn file_sched_drop_orphan() {
        let sched = Rc::new(IoScheduler::new());

        let file_sched1 = sched.get_file_scheduler((0, 0));
        drop(sched);
        drop(file_sched1);
    }

    #[test]
    fn file_sched_conflicts() {
        let sched = Rc::new(IoScheduler::new());

        let file_sched1 = sched.get_file_scheduler((0, 1));
        let file_sched2 = sched.get_file_scheduler((0, 2));
        assert!(!Rc::ptr_eq(&file_sched1.inner, &file_sched2.inner));

        assert_eq!(sched.file_schedulers.borrow().iter().count(), 2);
        drop(file_sched2);
        assert_eq!(sched.file_schedulers.borrow().iter().count(), 1);
        drop(file_sched1);
        assert_eq!(sched.file_schedulers.borrow().iter().count(), 0);
    }

    #[test]
    fn source_sched_lifetime() {
        let sched = Rc::new(IoScheduler::new());

        let file = sched.get_file_scheduler((0, 1));

        assert!(file.consume_scheduled(0..512, None).is_none());
        let sched_source1 = file.schedule(
            Source::new(Default::default(), 0, SourceType::Invalid, None, None),
            0..512,
        );
        let sched_source2 = file.consume_scheduled(0..512, None).unwrap();

        assert!(Rc::ptr_eq(&sched_source1.inner, &sched_source2.inner));

        assert_eq!(file.inner.sources.borrow().iter().count(), 1);
        drop(sched_source1);
        assert_eq!(file.inner.sources.borrow().iter().count(), 1);
        drop(sched_source2);
        assert_eq!(file.inner.sources.borrow().iter().count(), 0);
    }

    /// The reused range is the request's length, wherever in the file it is.
    #[test]
    fn a_reused_read_away_from_offset_zero_covers_only_the_request() {
        let sched = Rc::new(IoScheduler::new());
        let file = sched.get_file_scheduler((0, 1));
        let _in_flight = file.schedule(
            Source::new(Default::default(), 0, SourceType::Invalid, None, None),
            4096..8192,
        );
        let reused = file.consume_scheduled(4096..8192, None).unwrap();
        assert_eq!(reused.offseted_range, 0..4096);
    }

    /// A read that starts inside an in-flight one and ends within it reuses it.
    #[test]
    fn a_covering_read_that_starts_earlier_is_reused() {
        let sched = Rc::new(IoScheduler::new());
        let file = sched.get_file_scheduler((0, 1));
        let in_flight = file.schedule(
            Source::new(Default::default(), 0, SourceType::Invalid, None, None),
            0..16384,
        );
        let reused = file.consume_scheduled(4096..8192, None).unwrap();
        assert!(Rc::ptr_eq(&reused.inner, &in_flight.inner));
        assert_eq!(reused.offseted_range, 4096..8192);
    }

    /// A read that runs past the end of every in-flight one is not reused.
    #[test]
    fn a_partly_overlapping_read_is_not_reused() {
        let sched = Rc::new(IoScheduler::new());
        let file = sched.get_file_scheduler((0, 1));
        let _in_flight = file.schedule(
            Source::new(Default::default(), 0, SourceType::Invalid, None, None),
            0..4096,
        );
        assert!(file.consume_scheduled(2048..6144, None).is_none());
    }

    /// The covering read is found behind a shorter one that starts later.
    #[test]
    fn a_covering_read_is_found_behind_a_closer_one() {
        let sched = Rc::new(IoScheduler::new());
        let file = sched.get_file_scheduler((0, 1));
        let wide = file.schedule(
            Source::new(Default::default(), 0, SourceType::Invalid, None, None),
            0..16384,
        );
        let _narrow = file.schedule(
            Source::new(Default::default(), 0, SourceType::Invalid, None, None),
            4096..6144,
        );
        let reused = file.consume_scheduled(5120..12288, None).unwrap();
        assert!(Rc::ptr_eq(&reused.inner, &wide.inner));
        assert_eq!(reused.offseted_range, 5120..12288);
    }

    /// A read that failed is not handed to the next reader of its range, which
    /// would otherwise get the same error without a retry, and a later read
    /// covering the range is still found behind it.
    #[test]
    fn a_failed_read_is_not_reused() {
        let sched = Rc::new(IoScheduler::new());
        let file = sched.get_file_scheduler((0, 1));
        let failed = file.schedule(
            Source::new(Default::default(), 0, SourceType::Invalid, None, None),
            0..4096,
        );
        failed.inner.source.inner.borrow_mut().wakers.result =
            Some(Err(std::io::Error::from_raw_os_error(libc::EIO)));
        assert!(file.consume_scheduled(0..4096, None).is_none());

        let retried = file.schedule(
            Source::new(Default::default(), 0, SourceType::Invalid, None, None),
            0..4096,
        );
        let reused = file.consume_scheduled(1024..2048, None).unwrap();
        assert!(Rc::ptr_eq(&reused.inner, &retried.inner));
    }

    /// Tests dropping a `ScheduledSource` with a `ScheduledFile` but no io
    /// scheduler, with no host `ScheduledFile`, and with neither.
    #[test]
    fn source_sched_drop_orphan() {
        {
            let sched = Rc::new(IoScheduler::new());
            let file = sched.get_file_scheduler((0, 1));
            let _ = file.schedule(
                Source::new(Default::default(), 0, SourceType::Invalid, None, None),
                0..512,
            );
            drop(sched);
        }

        {
            let sched = Rc::new(IoScheduler::new());
            let file = sched.get_file_scheduler((0, 1));
            let _ = file.schedule(
                Source::new(Default::default(), 0, SourceType::Invalid, None, None),
                0..512,
            );
            drop(file);
        }

        {
            let sched = Rc::new(IoScheduler::new());
            let file = sched.get_file_scheduler((0, 1));
            let _ = file.schedule(
                Source::new(Default::default(), 0, SourceType::Invalid, None, None),
                0..512,
            );
            drop(sched);
            drop(file);
        }
    }

    async fn read_some(file: Rc<DmaFile>, r: Range<usize>) -> ReadResult {
        let read_buf = file
            .read_at(r.start as u64, r.end - r.start)
            .await
            .expect("failed to read");
        std::assert_eq!(read_buf.len(), r.end - r.start);
        for i in 0..read_buf.len() {
            std::assert_eq!(read_buf[i], (r.start + i) as u8);
        }
        read_buf
    }

    dma_file_test!(file_simple_dedup, path, _k, {
        let mut new_file = Rc::new(
            OpenOptions::new()
                .create(true)
                .write(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to create file"),
        );

        let mut buf = new_file.alloc_dma_buffer(512 << 10);
        for x in 0..512 << 10 {
            buf.as_bytes_mut()[x] = x as u8;
        }
        let res = new_file.write_at(buf, 0).await.expect("failed to write");
        assert_eq!(res, 512 << 10);
        assert_eq!(crate::executor().io_stats().all_rings().file_reads().0, 0);

        new_file = Rc::new(
            OpenOptions::new()
                .read(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to open file"),
        );
        new_file.attach_scheduler();

        let read_buf1 = read_some(new_file.clone(), 0..4096).await;
        let io_stats = crate::executor().io_stats().all_rings();
        assert_eq!(
            io_stats.file_reads().0,
            1,
            "we expect one IO to have been performed at this point"
        );
        assert_eq!(io_stats.file_deduped_reads().0, 0);

        let read_buf2 = read_some(new_file.clone(), 0..4096).await;
        let io_stats = crate::executor().io_stats().all_rings();
        assert_eq!(
            io_stats.file_reads().0,
            0,
            "should feed from the first buffer"
        );
        assert_eq!(io_stats.file_deduped_reads().0, 1);

        drop(read_buf1);
        let read_buf3 = read_some(new_file.clone(), 0..4096).await;
        let io_stats = crate::executor().io_stats().all_rings();
        assert_eq!(
            io_stats.file_reads().0,
            0,
            "initial buffer lifetime should have been extended"
        );
        assert_eq!(io_stats.file_deduped_reads().0, 1);

        drop(read_buf2);
        drop(read_buf3);
        let _ = read_some(new_file.clone(), 0..4096).await;
        let io_stats = crate::executor().io_stats().all_rings();
        assert_eq!(
            io_stats.file_reads().0,
            1,
            "all buffers are dead so this last read should trigger an IO request"
        );
        assert_eq!(io_stats.file_deduped_reads().0, 0);

        new_file.close_rc().await.expect("failed to close file");
    });

    dma_file_test!(file_simple_dedup_concurrent, path, _k, {
        let mut new_file = Rc::new(
            OpenOptions::new()
                .create(true)
                .write(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to create file"),
        );

        let mut buf = new_file.alloc_dma_buffer(512 << 10);
        for x in 0..512 << 10 {
            buf.as_bytes_mut()[x] = x as u8;
        }
        let res = new_file.write_at(buf, 0).await.expect("failed to write");
        assert_eq!(res, 512 << 10);
        assert_eq!(crate::executor().io_stats().all_rings().file_reads().0, 0);

        new_file = Rc::new(
            OpenOptions::new()
                .read(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to open file"),
        );
        new_file.attach_scheduler();

        let read_buf1 = read_some(new_file.clone(), 0..4096);
        let read_buf2 = read_some(new_file.clone(), 0..4096);
        assert_eq!(crate::executor().io_stats().all_rings().file_reads().0, 0);

        join!(read_buf1, read_buf2);

        let io_stats = crate::executor().io_stats().all_rings();
        assert_eq!(
            io_stats.file_reads().0,
            1,
            "should feed from the first buffer"
        );
        assert_eq!(io_stats.file_deduped_reads().0, 1);
        new_file.close_rc().await.expect("failed to close file");
    });

    async fn a_scheduled_file_of(path: &std::path::Path, size: usize) -> Rc<DmaFile> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .dma_open(path.join("testfile"))
            .await
            .expect("failed to create file");
        let mut buf = file.alloc_dma_buffer(size);
        buf.as_bytes_mut().fill(7);
        file.write_at(buf, 0).await.expect("failed to write");
        file.close().await.expect("failed to close file");
        let file = Rc::new(
            OpenOptions::new()
                .read(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to open file"),
        );
        file.attach_scheduler();
        file
    }

    fn deduped_reads() -> (u64, u64) {
        crate::executor()
            .io_stats()
            .all_rings()
            .file_deduped_reads()
    }

    dma_file_test!(
        a_shared_read_is_counted_when_its_sharer_takes_the_result,
        path,
        _k,
        {
            let file = a_scheduled_file_of(&path, 4096).await;
            let first = file.start_read_aligned(0, 4096);
            let second = file.start_read_aligned(0, 4096);
            first.collect_rw().await.unwrap();
            assert_eq!(deduped_reads(), (0, 0), "counted before the sharer had it");

            assert_eq!(second.result().unwrap().unwrap(), 4096);
            assert_eq!(deduped_reads(), (1, 4096));
            drop((first, second));
            file.close_rc().await.expect("failed to close file");
        }
    );

    dma_file_test!(
        a_shared_read_is_counted_once_however_often_its_sharer_looks,
        path,
        _k,
        {
            let file = a_scheduled_file_of(&path, 4096).await;
            let first = file.start_read_aligned(0, 4096);
            let second = file.start_read_aligned(0, 4096);
            let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
            for _ in 0..3 {
                assert!(second.poll_collect_rw(&mut cx).is_pending());
            }
            let copy = second.clone();
            first.collect_rw().await.unwrap();
            for _ in 0..3 {
                assert!(copy.result().is_some());
                assert!(second.poll_collect_rw(&mut cx).is_ready());
            }

            assert_eq!(deduped_reads(), (1, 4096));
            drop((first, second));
            file.close_rc().await.expect("failed to close file");
        }
    );

    dma_file_test!(
        a_shared_read_its_sharer_never_took_is_not_counted,
        path,
        _k,
        {
            let file = a_scheduled_file_of(&path, 4096).await;
            let first = file.start_read_aligned(0, 4096);
            let second = file.start_read_aligned(0, 4096);
            first.collect_rw().await.unwrap();
            drop(second);

            assert_eq!(deduped_reads(), (0, 0));
            drop(first);
            file.close_rc().await.expect("failed to close file");
        }
    );

    dma_file_test!(
        a_shared_read_is_counted_to_its_sharer_for_the_bytes_it_asked_for,
        path,
        _k,
        {
            let file = a_scheduled_file_of(&path, 8192).await;
            let starter = crate::executor().current_task_queue();
            let sharer = crate::executor().create_task_queue(
                crate::Shares::default(),
                crate::Latency::NotImportant,
                "sharer",
            );
            let deduped = |queue| {
                crate::executor()
                    .task_queue_io_stats(queue)
                    .unwrap()
                    .all_rings()
                    .file_deduped_reads()
            };
            let share_in = |queue| {
                let file = file.clone();
                crate::spawn_local_into(
                    async move {
                        assert_eq!(file.read_at(4096, 4096).await.unwrap().len(), 4096);
                    },
                    queue,
                )
                .unwrap()
            };

            let started = file.start_read_aligned(0, 8192);
            share_in(sharer).await;
            assert_eq!(deduped(sharer), (1, 4096), "shared while in flight");
            assert_eq!(deduped(starter), (0, 0));

            assert!(started.result().is_some());
            share_in(sharer).await;
            assert_eq!(deduped(sharer), (1, 4096), "shared once complete");
            assert_eq!(deduped(starter), (0, 0));
            drop(started);
            file.close_rc().await.expect("failed to close file");
        }
    );

    dma_file_test!(
        a_shared_read_is_counted_to_the_queue_that_asked_for_it,
        path,
        _k,
        {
            let file = a_scheduled_file_of(&path, 4096).await;
            let taker = crate::executor().current_task_queue();
            let asker = crate::executor().create_task_queue(
                crate::Shares::default(),
                crate::Latency::NotImportant,
                "asker",
            );
            let deduped = |queue| {
                crate::executor()
                    .task_queue_io_stats(queue)
                    .unwrap()
                    .all_rings()
                    .file_deduped_reads()
            };

            let started = file.start_read_aligned(0, 4096);
            let shared = crate::spawn_local_into(
                crate::enclose! { (file) async move { file.start_read_aligned(0, 4096) } },
                asker,
            )
            .unwrap()
            .await;
            assert_eq!(shared.collect_rw().await.unwrap(), 4096);
            assert_eq!(deduped(asker), (1, 4096));
            assert_eq!(deduped(taker), (0, 0));
            drop((started, shared));
            file.close_rc().await.expect("failed to close file");
        }
    );

    #[test]
    fn a_queue_that_only_shared_reads_is_still_known_once_its_stats_are_read() {
        for dir in make_test_directories("dma-a_queue_that_only_shared_reads") {
            let path = dir.path.clone();
            let executor = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .make()
                .unwrap();
            executor.run(async move {
                let file = a_scheduled_file_of(&path, 4096).await;
                let sharer = crate::executor().create_task_queue(
                    crate::Shares::default(),
                    crate::Latency::NotImportant,
                    "sharer",
                );
                let deduped = || {
                    crate::executor()
                        .task_queue_io_stats(sharer)
                        .map(|stats| stats.all_rings().file_deduped_reads())
                        .ok()
                };

                let started = file.start_read_aligned(0, 4096);
                crate::spawn_local_into(
                    crate::enclose! { (file) async move {
                        assert_eq!(file.read_at(0, 4096).await.unwrap().len(), 4096);
                    }},
                    sharer,
                )
                .unwrap()
                .await;
                assert_eq!(deduped(), Some((1, 4096)));
                assert_eq!(deduped(), Some((0, 0)));
                drop(started);
                file.close_rc().await.expect("failed to close file");
            });
        }
    }

    dma_file_test!(
        a_shared_read_records_its_latency_to_the_queue_that_took_it,
        path,
        _k,
        {
            let file = a_scheduled_file_of(&path, 4096).await;
            let starter = crate::executor().current_task_queue();
            let sharer = crate::executor().create_task_queue(
                crate::Shares::default(),
                crate::Latency::NotImportant,
                "sharer",
            );
            let latencies = |queue| {
                let stats = crate::executor().task_queue_io_stats(queue).unwrap();
                let stats = stats.all_rings();
                (
                    stats.pre_reactor_io_scheduler_latency_us().count(),
                    stats.io_latency_us().count(),
                    stats.post_reactor_io_scheduler_latency_us().count(),
                )
            };
            latencies(starter);

            let started = file.start_read_aligned(0, 4096);
            crate::spawn_local_into(
                crate::enclose! { (file) async move {
                    assert_eq!(file.read_at(0, 4096).await.unwrap().len(), 4096);
                }},
                sharer,
            )
            .unwrap()
            .await;
            assert_eq!(started.result().unwrap().unwrap(), 4096);
            assert_eq!(latencies(sharer), (1, 1, 1));
            assert_eq!(latencies(starter), (0, 0, 0));
            drop(started);
            file.close_rc().await.expect("failed to close file");
        }
    );

    #[test]
    fn a_read_polled_inside_its_wake_records_its_latency() {
        for dir in make_test_directories("dma-a_read_polled_inside_its_wake") {
            let path = dir.path.clone();
            let executor = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .record_io_latencies(true)
                .make()
                .unwrap();
            executor.run(async move {
                let file = a_scheduled_file_of(&path, 4096).await;
                let asker = crate::executor().create_task_queue(
                    crate::Shares::default(),
                    crate::Latency::NotImportant,
                    "asker",
                );
                let latencies = |stats: crate::IoStats| {
                    let stats = stats.all_rings();
                    (
                        stats.pre_reactor_io_scheduler_latency_us().count(),
                        stats.io_latency_us().count(),
                        stats.post_reactor_io_scheduler_latency_us().count(),
                    )
                };
                drop(crate::executor().io_stats());

                let read = Rc::new(Cell::new(None));
                crate::spawn_local_into(
                    crate::enclose! { (file, read) async move {
                        crate::test_utils::poll_on_wake(async move {
                            let reading = file.start_read_aligned(0, 4096);
                            read.set(Some(reading.collect_rw().await.unwrap()));
                        });
                    }},
                    asker,
                )
                .unwrap()
                .await;
                for _ in 0..1000 {
                    if read.get().is_some() {
                        break;
                    }
                    crate::timer::sleep(std::time::Duration::from_millis(1)).await;
                }
                assert_eq!(read.get(), Some(4096));
                assert_eq!(latencies(crate::executor().io_stats()), (1, 1, 1));
                let asked = crate::executor().task_queue_io_stats(asker).unwrap();
                assert_eq!(latencies(asked), (1, 1, 1));
                let asked = crate::executor().task_queue_io_stats(asker).unwrap();
                assert_eq!(latencies(asked), (0, 0, 0));
                assert_eq!(latencies(crate::executor().io_stats()), (0, 0, 0));
                file.close_rc().await.expect("failed to close file");
            });
        }
    }

    #[test]
    fn a_shared_read_polled_inside_its_wake_is_counted() {
        for dir in make_test_directories("dma-a_shared_read_polled_inside_its_wake") {
            let path = dir.path.clone();
            let executor = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .make()
                .unwrap();
            executor.run(async move {
                let file = a_scheduled_file_of(&path, 4096).await;
                let started = file.start_read_aligned(0, 4096);
                let read = Rc::new(Cell::new(None));
                crate::test_utils::poll_on_wake(crate::enclose! { (file, read) async move {
                    let shared = file.start_read_aligned(0, 4096);
                    read.set(Some(shared.collect_rw().await.unwrap()));
                }});
                assert_eq!(read.get(), None, "the read completed before it was shared");
                assert_eq!(started.collect_rw().await.unwrap(), 4096);
                assert_eq!(read.get(), Some(4096), "the read polled inside its wake");
                assert_eq!(deduped_reads(), (1, 4096));
                drop(started);
                file.close_rc().await.expect("failed to close file");
            });
        }
    }

    dma_file_test!(file_offset_dedup, path, _k, {
        let mut new_file = Rc::new(
            OpenOptions::new()
                .create(true)
                .write(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to create file"),
        );

        let mut buf = new_file.alloc_dma_buffer(512 << 10);
        for x in 0..512 << 10 {
            buf.as_bytes_mut()[x] = x as u8;
        }
        let res = new_file.write_at(buf, 0).await.expect("failed to write");
        assert_eq!(res, 512 << 10);
        assert_eq!(crate::executor().io_stats().all_rings().file_reads().0, 0);

        new_file = Rc::new(
            OpenOptions::new()
                .read(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to open file"),
        );
        new_file.attach_scheduler();

        let _first = read_some(new_file.clone(), 0..16384).await;
        let io_stats = crate::executor().io_stats().all_rings();
        assert_eq!(
            io_stats.file_reads().0,
            1,
            "we expect one IO to have been performed at this point"
        );
        assert_eq!(io_stats.file_deduped_reads().0, 0);

        let _second = read_some(new_file.clone(), 67..578).await;
        let io_stats = crate::executor().io_stats().all_rings();
        assert_eq!(
            io_stats.file_reads().0,
            0,
            "should feed from the first buffer"
        );
        assert_eq!(io_stats.file_deduped_reads().0, 1);
        new_file.close_rc().await.expect("failed to close file");
    });

    dma_file_test!(file_opt_out_dedup, path, _k, {
        let mut new_file = Rc::new(
            OpenOptions::new()
                .create(true)
                .write(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to create file"),
        );

        let mut buf = new_file.alloc_dma_buffer(512 << 10);
        for x in 0..512 << 10 {
            buf.as_bytes_mut()[x] = x as u8;
        }
        let res = new_file.write_at(buf, 0).await.expect("failed to write");
        assert_eq!(res, 512 << 10);
        assert_eq!(crate::executor().io_stats().all_rings().file_reads().0, 0);

        new_file = Rc::new(
            OpenOptions::new()
                .read(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to open file"),
        );

        let _first = read_some(new_file.clone(), 0..4096).await;
        assert_eq!(crate::executor().io_stats().all_rings().file_reads().0, 1);

        let _second = read_some(new_file.clone(), 0..4096).await;
        let io_stats = crate::executor().io_stats().all_rings();
        assert_eq!(io_stats.file_reads().0, 1);
        assert_eq!(io_stats.file_deduped_reads().0, 0);
        new_file.close_rc().await.expect("failed to close file");
    });

    dma_file_test!(file_hard_link_dedup, path, _k, {
        let mut new_file = Rc::new(
            OpenOptions::new()
                .create(true)
                .write(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to create file"),
        );

        std::fs::hard_link(path.join("testfile"), path.join("link"))
            .expect("failed to create hard link");

        let linked_file = Rc::new(
            OpenOptions::new()
                .read(true)
                .dma_open(path.join("link"))
                .await
                .expect("failed to open file"),
        );
        linked_file.attach_scheduler();

        let mut buf = new_file.alloc_dma_buffer(512 << 10);
        for x in 0..512 << 10 {
            buf.as_bytes_mut()[x] = x as u8;
        }
        let res = new_file.write_at(buf, 0).await.expect("failed to write");
        assert_eq!(res, 512 << 10);
        assert_eq!(crate::executor().io_stats().all_rings().file_reads().0, 0);

        new_file = Rc::new(
            OpenOptions::new()
                .read(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to open file"),
        );
        new_file.attach_scheduler();

        let _first = read_some(new_file.clone(), 0..4096).await;
        assert_eq!(
            crate::executor().io_stats().all_rings().file_reads().0,
            1,
            "we expect one IO to have been performed at this point"
        );

        let _second = read_some(linked_file.clone(), 0..4096).await;
        let io_stats = crate::executor().io_stats().all_rings();
        assert_eq!(
            io_stats.file_reads().0,
            0,
            "should feed from the first buffer"
        );
        assert_eq!(io_stats.file_deduped_reads().0, 1);
        new_file.close_rc().await.expect("failed to close file");
        linked_file.close_rc().await.expect("failed to close file");
    });

    dma_file_test!(file_soft_link_dedup, path, _k, {
        let mut new_file = Rc::new(
            OpenOptions::new()
                .create(true)
                .write(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to create file"),
        );

        std::os::unix::fs::symlink(path.join("testfile"), path.join("link"))
            .expect("failed to create soft link");

        let linked_file = Rc::new(
            OpenOptions::new()
                .read(true)
                .dma_open(path.join("link"))
                .await
                .expect("failed to open file"),
        );
        linked_file.attach_scheduler();

        let mut buf = new_file.alloc_dma_buffer(512 << 10);
        for x in 0..512 << 10 {
            buf.as_bytes_mut()[x] = x as u8;
        }
        let res = new_file.write_at(buf, 0).await.expect("failed to write");
        assert_eq!(res, 512 << 10);
        assert_eq!(crate::executor().io_stats().all_rings().file_reads().0, 0);

        new_file = Rc::new(
            OpenOptions::new()
                .read(true)
                .dma_open(path.join("testfile"))
                .await
                .expect("failed to open file"),
        );
        new_file.attach_scheduler();

        let _first = read_some(new_file.clone(), 0..4096).await;
        assert_eq!(
            crate::executor().io_stats().all_rings().file_reads().0,
            1,
            "we expect one IO to have been performed at this point"
        );

        let _second = read_some(linked_file.clone(), 0..4096).await;
        let io_stats = crate::executor().io_stats().all_rings();
        assert_eq!(
            io_stats.file_reads().0,
            0,
            "should feed from the first buffer"
        );
        assert_eq!(io_stats.file_deduped_reads().0, 1);
        new_file.close_rc().await.expect("failed to close file");
        linked_file.close_rc().await.expect("failed to close file");
    });
}
