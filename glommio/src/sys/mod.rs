//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use ahash::AHashMap;
use log::debug;
use nix::sys::socket::SockaddrLike;
use std::{
    fmt, io,
    io::Error,
    mem::{ManuallyDrop, MaybeUninit},
    net::{Shutdown, TcpStream},
    os::unix::io::{AsRawFd, FromRawFd, RawFd},
    ptr::{self, NonNull},
    rc::Rc,
    sync::{atomic::Ordering, Arc, RwLock},
    task::Waker,
    time::Duration,
};

pub(super) mod blocking;
pub(crate) mod hardware_topology;
#[cfg(test)]
pub(crate) mod test_support;

macro_rules! syscall {
    ($fn:ident $args:tt) => {{
        let res = unsafe { libc::$fn $args };
        if res == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(res)
        }
    }};
}

const FS_XFLAG_EXTSIZE: u32 = 0x00000800;

#[repr(C, packed)]
pub struct Fsxattr {
    fsx_xflags: u32,
    fsx_extsize: u32,
    fsx_nextents: u32,
    fsx_projid: u32,
    fsx_cowextsize: u32,
    fsx_pad: u64,
}

const FS_SETXATTR_MAGIC: u8 = b'X';
const FS_GETXATTR_TYPE_MODE: u8 = 31;
const FS_SETXATTR_TYPE_MODE: u8 = 32;
ioctl_read!(
    get_fsxattr,
    FS_SETXATTR_MAGIC,
    FS_GETXATTR_TYPE_MODE,
    Fsxattr
);
ioctl_write_ptr!(
    set_fsxattr,
    FS_SETXATTR_MAGIC,
    FS_SETXATTR_TYPE_MODE,
    Fsxattr
);

/// The file's current extended attributes, which a set replaces wholesale.
fn fs_xattr(fd: RawFd) -> nix::Result<Fsxattr> {
    let mut attr = MaybeUninit::<Fsxattr>::uninit();
    unsafe {
        get_fsxattr(fd, attr.as_mut_ptr())?;
        Ok(attr.assume_init())
    }
}

/// Changes only the extent size hint. The set replaces every attribute, so
/// the others are read first and written back as they were.
pub(crate) fn fs_hint_extentsize(fd: RawFd, size: usize) -> nix::Result<i32> {
    let mut attr = fs_xattr(fd)?;
    attr.fsx_xflags |= FS_XFLAG_EXTSIZE;
    attr.fsx_extsize = size as u32;
    unsafe { set_fsxattr(fd, &attr) }
}

pub(crate) fn truncate_file(fd: RawFd, size: u64) -> io::Result<()> {
    syscall!(ftruncate(fd, size as i64))?;
    Ok(())
}

/// A duplicate of `fd` that is closed on exec, like every descriptor glommio
/// opens.
pub(crate) fn duplicate_file(fd: RawFd) -> io::Result<RawFd> {
    syscall!(fcntl(fd, libc::F_DUPFD_CLOEXEC, 0))
}

pub(crate) fn create_eventfd() -> io::Result<RawFd> {
    syscall!(eventfd(0, libc::O_CLOEXEC))
}

#[cfg_attr(loom, allow(dead_code))]
pub(crate) fn write_eventfd(eventfd: RawFd) {
    let buf = [1u64; 1];
    let ret = syscall!(write(eventfd, &buf as *const u64 as _, 8)).unwrap();
    assert_eq!(ret, 8);
}

pub(crate) fn direct_io_ify(fd: RawFd, flags: libc::c_int) -> io::Result<()> {
    syscall!(fcntl(fd, libc::F_SETFL, flags | libc::O_DIRECT))?;
    Ok(())
}

/// This essentially converts the nix errors into something we can integrate with
/// the rest of the crate.
///
/// Unnamed unix sockets have a len of 0. Technically we should make sure this
/// has family = `AF_UNIX`, but if len == 0 the OS may not have written
/// anything here. If this is not supposed to be unix, the upper layers will
/// complain.
pub(crate) unsafe fn ssptr_to_sockaddr<T: SockaddrLike>(
    ss: MaybeUninit<nix::sys::socket::sockaddr_storage>,
    len: usize,
) -> io::Result<T> {
    if len == 0 {
        let addr = nix::sys::socket::UnixAddr::new("").unwrap();
        Ok(T::from_raw(addr.as_ptr() as *const _, Some(addr.len())).unwrap())
    } else {
        Ok(T::from_raw(ss.as_ptr() as *const _, Some(len as _)).unwrap())
    }
}

pub(crate) fn recvmsg_syscall<T: SockaddrLike>(
    fd: RawFd,
    buf: *mut u8,
    len: usize,
    flags: i32,
) -> io::Result<(usize, T)> {
    let mut iov = libc::iovec {
        iov_base: buf as *mut libc::c_void,
        iov_len: len,
    };

    let mut msg_name = MaybeUninit::<nix::sys::socket::sockaddr_storage>::uninit();
    let msg_namelen = std::mem::size_of::<nix::sys::socket::sockaddr_storage>() as libc::socklen_t;

    let mut hdr = unsafe { std::mem::zeroed::<libc::msghdr>() };
    hdr.msg_name = msg_name.as_mut_ptr() as *mut libc::c_void;
    hdr.msg_namelen = msg_namelen;
    hdr.msg_iov = &mut iov as *mut libc::iovec;
    hdr.msg_iovlen = 1;

    let x = syscall!(recvmsg(fd, &mut hdr, flags)).map(|x| x as usize)?;
    let addr = unsafe { ssptr_to_sockaddr(msg_name, hdr.msg_namelen as _)? };
    Ok((x, addr))
}

mod dma_buffer;
#[cfg(all(test, loom))]
mod loom_tests;
mod sync;
pub(crate) use self::sync::fence;
pub(crate) mod source;
pub(crate) mod sysfs;
mod uring;

pub use self::dma_buffer::DmaBuffer;
use self::sync::{AtomicBool, Mutex};
pub(crate) use self::{source::*, uring::*};
use crate::error::{ExecutorErrorKind, GlommioError};
use crossbeam::utils::CachePadded;
use smallvec::SmallVec;
use std::{convert::TryFrom, ops::Deref};

#[derive(Debug, Default)]
pub(crate) struct ReactorGlobalState {
    idgen: usize,
    /// `reactor_id` -> notifier
    sleep_notifiers: AHashMap<usize, std::sync::Weak<SleepNotifier>>,
}

impl ReactorGlobalState {
    /// Note how the id starts from 1. 0 means "no notifier present"
    fn new_local_state(&mut self) -> io::Result<Arc<SleepNotifier>> {
        self.idgen += 1;
        let id = self.idgen;
        if id == 0 || id == usize::MAX {
            return Err(GlommioError::<()>::ExecutorError(ExecutorErrorKind::InvalidId(id)).into());
        }

        let notifier = SleepNotifier::new(id)?;
        let res = self.sleep_notifiers.insert(id, Arc::downgrade(&notifier));
        assert!(res.is_none());
        Ok(notifier)
    }
}

#[derive(Copy, Clone)]
pub(super) struct OsError(i32);

#[derive(Debug, Copy, Clone)]
pub(super) enum OsResult {
    Ok(usize),
    Err(OsError),
}

impl From<io::Result<usize>> for OsResult {
    fn from(other: io::Result<usize>) -> Self {
        match other {
            io::Result::Ok(v) => OsResult::Ok(v),
            io::Result::Err(err) => OsResult::Err(OsError(err.raw_os_error().unwrap())),
        }
    }
}

impl From<&io::Result<usize>> for OsResult {
    fn from(other: &io::Result<usize>) -> Self {
        match other {
            io::Result::Ok(v) => OsResult::Ok(*v),
            io::Result::Err(err) => OsResult::Err(OsError(err.raw_os_error().unwrap())),
        }
    }
}

impl From<OsResult> for io::Result<usize> {
    fn from(res: OsResult) -> Self {
        match res {
            OsResult::Ok(v) => io::Result::Ok(v),
            OsResult::Err(err) => io::Result::Err(err.into()),
        }
    }
}

impl From<OsError> for io::Error {
    fn from(err: OsError) -> Self {
        Error::from_raw_os_error(err.0)
    }
}

impl fmt::Debug for OsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Error::from_raw_os_error(self.0).fmt(f)
    }
}

#[derive(Debug)]
pub(crate) struct SleepNotifier {
    id: usize,
    eventfd: std::fs::File,
    /// Cache-line-padded away from `foreign_wakes_lock` so awake executors
    /// checking `should_notify` from cross-thread notifiers stay in Shared
    /// MESI state without false sharing.
    should_notify: CachePadded<AtomicBool>,
    foreign_wakes: crossbeam::channel::Receiver<Waker>,
    waker_sender: crossbeam::channel::Sender<Waker>,
    foreign_wakes_closed: AtomicBool,
    foreign_wakes_lock: Mutex<()>,
    /// Counts eventfd writes in place of making them, so loom can observe them.
    #[cfg(loom)]
    signals: self::sync::AtomicU64,
}

lazy_static! {
    static ref REACTOR_GLOBAL_STATE: RwLock<ReactorGlobalState> =
        RwLock::new(ReactorGlobalState::default());
    static ref REACTOR_DISCONNECTED: Arc<SleepNotifier> = SleepNotifier::new(usize::MAX).unwrap();
}

pub(super) fn new_sleep_notifier() -> io::Result<Arc<SleepNotifier>> {
    let mut state = REACTOR_GLOBAL_STATE.write().unwrap();
    state.new_local_state()
}

pub(crate) fn get_sleep_notifier_for(id: usize) -> Option<Arc<SleepNotifier>> {
    if id == usize::MAX {
        Some(REACTOR_DISCONNECTED.clone())
    } else {
        let state = REACTOR_GLOBAL_STATE.read().unwrap();
        state.sleep_notifiers.get(&id).and_then(|x| x.upgrade())
    }
}

impl SleepNotifier {
    pub(crate) fn new(id: usize) -> io::Result<Arc<Self>> {
        let eventfd = unsafe { std::fs::File::from_raw_fd(create_eventfd()?) };
        let (waker_sender, foreign_wakes) = crossbeam::channel::unbounded();

        Ok(Arc::new(Self {
            eventfd,
            id,
            should_notify: CachePadded::new(AtomicBool::new(false)),
            waker_sender,
            foreign_wakes,
            foreign_wakes_closed: AtomicBool::new(false),
            foreign_wakes_lock: Mutex::new(()),
            #[cfg(loom)]
            signals: self::sync::AtomicU64::new(0),
        }))
    }

    pub(crate) fn eventfd_fd(&self) -> RawFd {
        self.eventfd.as_raw_fd()
    }

    pub(crate) fn id(&self) -> usize {
        self.id
    }

    /// Wakes the owner if it is about to sleep, or always when `force`.
    ///
    /// Callers publish their work first, with a `Release` store or mutex
    /// unlock that the owner drains after its `SeqCst` fence in
    /// [`Self::sleep_unless_woken`]. The symmetric `SeqCst` fence here keeps
    /// the publish ahead of the load of `should_notify` in the C++20/Rust
    /// total order, so either the owner's drain observes the work or this
    /// load observes the owner going to sleep.
    ///
    /// Checking `should_notify.load(Relaxed)` before attempting the CAS keeps
    /// the cache line in Shared MESI state whenever the target executor is
    /// awake, avoiding RFO cache-line contention across shards.
    pub(crate) fn notify(&self, force: bool) {
        self::sync::fence(Ordering::SeqCst);
        let signaled = self.should_notify.load(Ordering::Relaxed)
            && self
                .should_notify
                .compare_exchange(true, false, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok();
        if signaled || force {
            self.signal();
        }
    }

    #[cfg(not(loom))]
    fn signal(&self) {
        write_eventfd(self.eventfd_fd());
    }

    #[cfg(loom)]
    fn signal(&self) {
        self.signals.fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(all(loom, test))]
    pub(super) fn signals(&self) -> u64 {
        self.signals.load(Ordering::SeqCst)
    }

    /// Queues a waker, and notifies the destination executor.
    ///
    /// The sender only errors out if the destination disconnected. That
    /// most likely happened because the remote executor already died, in which
    /// case they were no longer interested in this notification. But log.
    ///
    /// Dropping a waker can reenter this notifier, so the acceptance lock is
    /// released before dropping a rejected waker.
    pub(crate) fn queue_waker(&self, waker: Waker, force_notify: bool) {
        let guard = self.foreign_wakes_lock.lock().unwrap();
        if !self.accepts_foreign_wakes() {
            drop(guard);
            drop(waker);
            return;
        }
        let result = self.waker_sender.send(waker);
        drop(guard);

        if result.is_err() {
            debug!(
                "Executor {} cannot send the waker to its destination!",
                self.id()
            );
        }

        #[cfg(test)]
        test_support::after_foreign_wake_queued();

        self.notify(force_notify);
    }

    /// Whether a foreign waker can still be handed to the owning executor.
    pub(crate) fn accepts_foreign_wakes(&self) -> bool {
        !self.foreign_wakes_closed.load(Ordering::Acquire)
    }

    /// Rejects new foreign notifications and drops queued wakers on the owner.
    pub(crate) fn close_foreign_wakes(&self) {
        let guard = self.foreign_wakes_lock.lock().unwrap();
        self.foreign_wakes_closed.store(true, Ordering::Release);
        drop(guard);

        while let Ok(waker) = self.foreign_wakes.try_recv() {
            drop(waker);
        }
    }

    pub(crate) fn process_foreign_wakes(&self) -> usize {
        let mut processed = 0;
        while let Ok(waker) = self.foreign_wakes.try_recv() {
            processed += 1;
            wake!(waker);
        }
        processed
    }

    /// This will allow this `eventfd` to be notified. This should not happen
    /// for the placeholder (disconnected) case.
    pub(super) fn prepare_to_sleep(&self) {
        assert_ne!(self.id, usize::MAX);
        self.should_notify.store(true, Ordering::Relaxed);
    }

    pub(super) fn wake_up(&self) {
        self.should_notify.store(false, Ordering::Relaxed);
    }

    /// Lets foreign wakers know the owner is going to sleep, drains what they
    /// sent meanwhile, and sleeps only if that was nothing.
    ///
    /// The `SeqCst` fence pairs with the symmetric `SeqCst` fence in
    /// [`Self::notify`] and in unconnected shared-channel drops to establish
    /// a Dekker store-load ordering without process-wide `sys_membarrier` IPIs.
    ///
    /// Notification is turned off again on every way out, so a wake that
    /// arrives while the owner is awake does not write the eventfd. That is
    /// safe because the owner announces itself again before any later sleep.
    pub(super) fn sleep_unless_woken(
        &self,
        drain: impl FnOnce() -> usize,
        sleep: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<usize> {
        self.prepare_to_sleep();
        self::sync::fence(Ordering::SeqCst);
        let events = drain();
        let slept = if events == 0 { sleep() } else { Ok(()) };
        self.wake_up();
        slept.map(|()| events)
    }
}

impl Drop for SleepNotifier {
    /// The other side may still be holding a reference in which case the notifier
    /// will be freed later. However, we can't receive notifications anymore
    /// so memory must be zeroed here.
    fn drop(&mut self) {
        let mut state = REACTOR_GLOBAL_STATE.write().unwrap();
        self.wake_up();
        state.sleep_notifiers.remove(&self.id).unwrap();
    }
}

#[derive(Debug)]
pub(crate) enum DmaSource {
    Owned(DmaBuffer),
    Shared(Rc<DmaBuffer>),
}

impl DmaSource {
    fn registered_index_in(&self, pool: &uring::UringBufferAllocator) -> Option<u32> {
        match self {
            DmaSource::Owned(buffer) => buffer.registered_index_in(pool),
            DmaSource::Shared(buffer) => buffer.registered_index_in(pool),
        }
    }
}

impl Deref for DmaSource {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        match &self {
            Self::Owned(buffer) => buffer.as_bytes(),
            Self::Shared(buffer) => buffer.as_bytes(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum IoBuffer {
    DmaSink(DmaBuffer),
    DmaSource(DmaSource),
    Buffered(Vec<u8>),
}

impl Deref for IoBuffer {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        match &self {
            IoBuffer::DmaSink(buffer) => buffer.as_bytes(),
            IoBuffer::DmaSource(buffer) => buffer.deref(),
            IoBuffer::Buffered(buffer) => buffer.as_slice(),
        }
    }
}

#[derive(Debug, Copy, Clone)]
pub(crate) enum DirectIo {
    Enabled,
    Disabled,
}

/// You can be NonPollable and Buffered: that is the case for a Direct I/O file
/// dispatched, say, on a RAID array (RAID do not currently support Poll, but it
/// happily supports Direct I/O). So this is a 2 x 2 = 4 Matrix of possibilities
/// meaning we can't conflate Pollable and the buffer type.
#[derive(Debug, Copy, Clone)]
pub(crate) enum PollableStatus {
    /// The pollable ring only supports Direct I/O, so always true.
    Pollable,
    /// Non-pollable can go either way
    NonPollable(DirectIo),
}

/// Code imported from libc crate.
///
/// `libc::statx` isn't used because it's not available when targeting musl
#[derive(Debug, Clone)]
#[repr(C)]
pub struct Statx {
    pub stx_mask: u32,
    pub stx_blksize: u32,
    pub stx_attributes: u64,
    pub stx_nlink: u32,
    pub stx_uid: u32,
    pub stx_gid: u32,
    pub stx_mode: u16,
    __statx_pad1: [u16; 1],
    pub stx_ino: u64,
    pub stx_size: u64,
    pub stx_blocks: u64,
    pub stx_attributes_mask: u64,
    pub stx_atime: StatxTimestamp,
    pub stx_btime: StatxTimestamp,
    pub stx_ctime: StatxTimestamp,
    pub stx_mtime: StatxTimestamp,
    pub stx_rdev_major: u32,
    pub stx_rdev_minor: u32,
    pub stx_dev_major: u32,
    pub stx_dev_minor: u32,
    pub stx_mnt_id: u64,
    pub stx_dio_mem_align: u32,
    pub stx_dio_offset_align: u32,
    __statx_pad3: [u64; 12],
}

#[derive(Debug, Clone)]
#[repr(C)]
pub struct StatxTimestamp {
    pub tv_sec: i64,
    pub tv_nsec: u32,
    pub __statx_timestamp_pad1: [i32; 1],
}

/// Heap-resident buffer holding the peer address and address-length output
/// fields written by `IORING_OP_ACCEPT`.
#[repr(C)]
struct AcceptAddrBuf {
    storage: MaybeUninit<nix::sys::socket::sockaddr_storage>,
    len: libc::socklen_t,
}

/// Heap-pinned uninitialised storage for a peer address filled in by
/// `IORING_OP_ACCEPT`.
///
/// Storing the output buffer behind `NonNull<AcceptAddrBuf>` isolates the
/// kernel-written bytes from `RefCell<InnerSource>` borrows, preventing
/// Stacked Borrows and Tree Borrows invalidation when `InnerSource` is
/// borrowed mutably for waker registration, cancellation, or completion while
/// the accept SQE is in flight.
pub struct SockAddrStorage {
    ptr: NonNull<AcceptAddrBuf>,
}

impl fmt::Debug for SockAddrStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SockAddrStorage")
            .field("ptr", &self.ptr)
            .finish()
    }
}

impl SockAddrStorage {
    /// Allocates a heap-pinned output buffer initialized with the maximum
    /// `sockaddr_storage` capacity.
    ///
    /// # Safety
    ///
    /// `Box::into_raw` never returns a null pointer, so
    /// `NonNull::new_unchecked` is sound.
    pub fn uninit() -> Self {
        let raw = Box::into_raw(Box::new(AcceptAddrBuf {
            storage: MaybeUninit::uninit(),
            len: std::mem::size_of::<nix::sys::socket::sockaddr_storage>() as libc::socklen_t,
        }));
        let ptr = unsafe { NonNull::new_unchecked(raw) };
        SockAddrStorage { ptr }
    }

    /// Address and length pointers for handing to the kernel.
    ///
    /// Both pointers are projected directly from `self.ptr` via
    /// `ptr::addr_of_mut!` without forming intermediate Rust references to
    /// `AcceptAddrBuf`, so subsequent `&InnerSource` or `&mut InnerSource`
    /// borrows do not retag or invalidate them while the kernel writes both
    /// fields. The owning [`Source`] (retained in `SourceMap` until CQE
    /// retirement or ring teardown) guarantees the allocation stays live.
    ///
    /// # Safety
    ///
    /// `self.ptr` points to a live, properly aligned `AcceptAddrBuf` heap
    /// allocation owned exclusively by `self` until `Drop`.
    pub(crate) fn as_raw_parts(&self) -> (*mut libc::sockaddr, *mut libc::socklen_t) {
        let base = self.ptr.as_ptr();
        unsafe {
            (
                ptr::addr_of_mut!((*base).storage).cast::<libc::sockaddr>(),
                ptr::addr_of_mut!((*base).len),
            )
        }
    }
}

impl Drop for SockAddrStorage {
    /// Frees the heap-pinned `AcceptAddrBuf` owned by this [`SockAddrStorage`].
    ///
    /// # Safety
    ///
    /// `self.ptr` was produced by `Box::into_raw` in [`SockAddrStorage::uninit`]
    /// and is never aliased or freed elsewhere; [`SockAddrStorage`] is only
    /// dropped after its owning [`Source`] has retired from the kernel (or was
    /// cancelled prior to submission, or after ring teardown closed the ring).
    fn drop(&mut self) {
        unsafe {
            drop(Box::from_raw(self.ptr.as_ptr()));
        }
    }
}

/// The kernel's `struct __kernel_timespec`, laid out the same as
/// `io_uring::types::Timespec` so the submission path can pass a pointer to
/// one without copying it.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub(crate) struct KernelTimespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

/// `io-uring` is a separate crate, so hold it to that layout here: a change
/// there would otherwise show up as a timeout of garbage duration.
const _: () = {
    assert!(
        std::mem::size_of::<KernelTimespec>() == std::mem::size_of::<io_uring::types::Timespec>()
    );
    assert!(
        std::mem::align_of::<KernelTimespec>() == std::mem::align_of::<io_uring::types::Timespec>()
    );
};

#[derive(Clone, Copy)]
pub(crate) struct TimeSpec64 {
    raw: KernelTimespec,
}

impl Default for TimeSpec64 {
    fn default() -> TimeSpec64 {
        TimeSpec64 {
            raw: KernelTimespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        }
    }
}

impl fmt::Debug for TimeSpec64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let duration = Duration::from(self);
        fmt::Debug::fmt(&duration, f)
    }
}

impl From<&'_ TimeSpec64> for Duration {
    fn from(ts: &TimeSpec64) -> Self {
        Duration::new(ts.raw.tv_sec as u64, ts.raw.tv_nsec as u32)
    }
}

impl From<TimeSpec64> for Duration {
    fn from(ts: TimeSpec64) -> Self {
        Duration::new(ts.raw.tv_sec as u64, ts.raw.tv_nsec as u32)
    }
}

impl TryFrom<Duration> for TimeSpec64 {
    type Error = TimeSpec64;

    /// Tries to convert the [`std::time::Duration`] into a [`TimeSpec64`].
    /// Returns [`Ok(TimeSpec64)`] if the duration can be natively represented
    /// or [`Err(TimeSpec64)`] if the duration was truncated to
    /// [`TimeSpec64::MAX`].
    fn try_from(dur: Duration) -> Result<Self, Self::Error> {
        if let Ok(secs) = i64::try_from(dur.as_secs()) {
            Ok(TimeSpec64 {
                raw: KernelTimespec {
                    tv_sec: secs,
                    tv_nsec: dur.subsec_nanos() as libc::c_longlong,
                },
            })
        } else {
            Err(TimeSpec64::MAX)
        }
    }
}

impl TimeSpec64 {
    pub const MAX: TimeSpec64 = TimeSpec64 {
        raw: KernelTimespec {
            tv_sec: i64::MAX,
            tv_nsec: 999_999_999,
        },
    };

    /// Returns the underlying C-ABI [`KernelTimespec`] value.
    pub(crate) const fn raw(self) -> KernelTimespec {
        self.raw
    }

    /// Converts `dur` into a [`TimeSpec64`], saturating to [`TimeSpec64::MAX`]
    /// if `dur` exceeds what `__kernel_timespec` can represent.
    pub(crate) fn from_duration_saturating(dur: Duration) -> Self {
        match Self::try_from(dur) {
            Ok(ts) | Err(ts) => ts,
        }
    }
}

pub(super) struct Latencies {
    /// The timestamp at which the source was added to the IO queue of the
    /// reactor
    pub(super) queued_at: std::time::Instant,

    /// The timestamp at which the source was submitted to the kernel
    pub(super) submitted_at: std::time::Instant,

    /// The timestamp at which the reactor fulfilled the source
    pub(super) fulfilled_at: std::time::Instant,
}

/// Tasks interested in events on a source.
#[derive(Debug)]
pub(super) struct Wakers {
    /// Raw result of the operation.
    pub(super) result: Option<io::Result<usize>>,

    /// The timestamp at which the source was added to the IO queue of the
    /// reactor
    pub(super) queued_at: Option<std::time::Instant>,

    /// The timestamp at which the source was submitted to the kernel
    pub(super) submitted_at: Option<std::time::Instant>,

    /// The timestamp at which the reactor fulfilled the source
    pub(super) fulfilled_at: Option<std::time::Instant>,

    /// Tasks waiting for the next event.
    pub(super) waiters: SmallVec<[Waker; 1]>,
}

impl Wakers {
    pub(super) fn new() -> Self {
        Wakers {
            result: None,
            queued_at: None,
            submitted_at: None,
            fulfilled_at: None,
            waiters: Default::default(),
        }
    }

    /// Takes the waiters out, to be woken with [`wake_all`] once the source
    /// is no longer borrowed. A lone waiter, the common case, is popped
    /// rather than the list moved.
    pub(super) fn take_waiters(&mut self) -> TakenWaiters {
        match self.waiters.len() {
            0 => TakenWaiters::None,
            1 => TakenWaiters::One(self.waiters.pop().unwrap()),
            _ => TakenWaiters::Many(std::mem::take(&mut self.waiters)),
        }
    }

    fn timestamps(&mut self) -> Option<Latencies> {
        if self.queued_at.is_none() || self.submitted_at.is_none() || self.fulfilled_at.is_none() {
            None
        } else {
            Some(Latencies {
                queued_at: self.queued_at.take().unwrap(),
                submitted_at: self.submitted_at.take().unwrap(),
                fulfilled_at: self.fulfilled_at.take().unwrap(),
            })
        }
    }
}

/// The waiters [`Wakers::take_waiters`] took out of a source.
pub(super) enum TakenWaiters {
    None,
    One(Waker),
    Many(SmallVec<[Waker; 1]>),
}

/// Wakes waiters taken with [`Wakers::take_waiters`], and says whether there
/// were any. Called with nothing borrowed, since a waker may poll its future
/// on the spot and that future looks at the source. Such a future can read
/// its result there, but not submit new I/O: no task queue is executing
/// during the reactor's pass, and a new source needs one.
pub(super) fn wake_all(waiters: TakenWaiters) -> bool {
    match waiters {
        TakenWaiters::None => false,
        TakenWaiters::One(waker) => {
            wake!(waker);
            true
        }
        TakenWaiters::Many(waiters) => {
            for waker in waiters {
                wake!(waker);
            }
            true
        }
    }
}

/// Shuts down the requested side of a socket.
///
/// This may not be a TCP stream, but that's okay: all we do is call
/// `shutdown()` on the raw descriptor. The only actual error may be
/// `ENOTCONN`; ignore everything else.
pub(crate) fn shutdown(raw: RawFd, how: Shutdown) -> io::Result<()> {
    let res = unsafe {
        let stream = ManuallyDrop::new(TcpStream::from_raw_fd(raw));
        stream.shutdown(how)
    };

    match res {
        Err(err) if err.kind() == io::ErrorKind::NotConnected => Err(err),
        _ => Ok(()),
    }
}
