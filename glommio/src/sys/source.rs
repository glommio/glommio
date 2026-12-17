//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2021 Datadog, Inc.
//!
use crate::{
    sys::{
        DmaBuffer, IoBuffer, KernelTimespec, OsResult, PollableStatus, ReactorQueue, SourceId,
        Statx, TimeSpec64, Wakers,
    },
    GlommioError, IoRequirements, ReactorErrorKind, RingIoStats, TaskQueueHandle,
};
use futures_lite::{future, io};
use std::{
    cell::{Ref, RefCell, RefMut},
    convert::TryFrom,
    ffi::CString,
    fmt,
    mem::MaybeUninit,
    os::unix::{
        ffi::OsStrExt,
        io::{FromRawFd, OwnedFd, RawFd},
    },
    path::Path,
    pin::Pin,
    ptr::{self, NonNull},
    rc::Rc,
    task::{Context, Poll, Waker},
    time::Duration,
};

/// A path in the form this platform's syscalls take it.
///
/// On Unix that is a NUL-terminated byte string. Windows would want a
/// NUL-terminated `Vec<u16>`, which is why this is a type of its own rather
/// than a `CString` spelled out at every call site: the conversion from
/// `Path` happens once, here, and the rest of the runtime holds whatever the
/// kernel wants.
///
/// It is kept rather than converted at submission because io_uring is handed
/// a pointer and reads it when it runs the operation, which is after the call
/// that submitted it has returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativePath(CString);

impl NativePath {
    pub(crate) fn as_ptr(&self) -> *const libc::c_char {
        self.0.as_ptr()
    }
}

impl TryFrom<&Path> for NativePath {
    type Error = io::Error;

    /// Fails with `InvalidInput` for a path holding an interior NUL, which
    /// cannot name a file, as std does. Every path operation converts here,
    /// so they all answer alike, and the kind survives conversion into an
    /// `io::Error`, which an OS code without a kind of its own would not.
    fn try_from(path: &Path) -> io::Result<Self> {
        CString::new(path.as_os_str().as_bytes())
            .map(NativePath)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path contains an interior NUL byte",
                )
            })
    }
}

/// A heap-allocated C-ABI `sockaddr_storage` whose raw pointer remains valid
/// across `RefCell<InnerSource>` borrows for the entire lifetime of an
/// in-flight `IORING_OP_CONNECT` submission.
///
/// Storing the allocation as `NonNull<libc::sockaddr_storage>` guarantees
/// C-ABI `#[repr(C)]` layout at offset 0 (avoiding assumptions about external
/// wrapper layouts) and prevents Stacked Borrows / Tree Borrows retagging when
/// `InnerSource` is borrowed mutably during cancellation or completion while
/// the kernel still holds the address pointer.
pub(crate) struct ConnectAddr {
    ptr: NonNull<libc::sockaddr_storage>,
    len: libc::socklen_t,
}

impl ConnectAddr {
    /// Allocates a heap-pinned `libc::sockaddr_storage` copying `addr.len()`
    /// bytes from `addr.as_ptr()`.
    ///
    /// # Safety
    ///
    /// - `libc::sockaddr_storage` is a plain C-ABI struct for which all-zero
    ///   bytes are a valid bit pattern, so `std::mem::zeroed()` is sound.
    /// - `addr.as_ptr()` is valid for reads of `addr.len()` bytes by the
    ///   [`SockaddrLike`](nix::sys::socket::SockaddrLike) contract, `storage`
    ///   is a freshly allocated distinct `Box<libc::sockaddr_storage>` whose
    ///   size is checked to be `>= len`, and copying as `MaybeUninit<u8>`
    ///   tolerates any padding bytes in `addr`, so `copy_nonoverlapping` is
    ///   sound.
    /// - `Box::into_raw` never returns a null pointer, so
    ///   `NonNull::new_unchecked` is sound.
    pub(crate) fn new(addr: impl nix::sys::socket::SockaddrLike) -> Self {
        let len = addr.len();
        assert!(
            len as usize <= std::mem::size_of::<libc::sockaddr_storage>(),
            "socket address length {len} exceeds sockaddr_storage"
        );
        let mut storage = Box::new(unsafe { std::mem::zeroed::<libc::sockaddr_storage>() });
        unsafe {
            std::ptr::copy_nonoverlapping(
                addr.as_ptr().cast::<MaybeUninit<u8>>(),
                (&mut *storage as *mut libc::sockaddr_storage).cast::<MaybeUninit<u8>>(),
                len as usize,
            );
        }
        let ptr = unsafe { NonNull::new_unchecked(Box::into_raw(storage)) };
        Self { ptr, len }
    }

    pub(crate) fn as_raw_parts(&self) -> (*const libc::sockaddr, libc::socklen_t) {
        (self.ptr.as_ptr().cast::<libc::sockaddr>(), self.len)
    }
}

impl fmt::Debug for ConnectAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectAddr")
            .field("ptr", &self.ptr)
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for ConnectAddr {
    /// Frees the heap-pinned `libc::sockaddr_storage` owned by this
    /// [`ConnectAddr`].
    ///
    /// # Safety
    ///
    /// `self.ptr` was produced by `Box::into_raw` in [`ConnectAddr::new`] and
    /// is never aliased or freed elsewhere; [`ConnectAddr`] is only dropped
    /// after its owning [`Source`](super::Source) has retired from the kernel.
    fn drop(&mut self) {
        unsafe {
            drop(Box::from_raw(self.ptr.as_ptr()));
        }
    }
}

/// Heap-resident `msghdr`, `iovec`, and peer `sockaddr_storage` for an
/// in-flight `IORING_OP_SENDMSG` submission.
#[repr(C)]
struct SendMsgInner {
    hdr: libc::msghdr,
    iov: libc::iovec,
    addr: MaybeUninit<libc::sockaddr_storage>,
}

/// Heap-pinned storage for an in-flight `IORING_OP_SENDMSG` submission.
///
/// Isolating `msghdr`, `iovec`, and `sockaddr_storage` behind a single
/// `NonNull<SendMsgInner>` heap allocation guarantees that `hdr`,
/// `hdr.msg_iov`, and `hdr.msg_name` keep valid provenance across
/// `RefCell<InnerSource>` mutable borrows (waker updates, cancellation, and
/// completion) under Stacked Borrows and Tree Borrows, while owning the
/// payload [`DmaBuffer`] for the full lifetime of the operation.
pub(crate) struct SendMsgStorage {
    ptr: NonNull<SendMsgInner>,
    _buf: DmaBuffer,
}

impl SendMsgStorage {
    /// Allocates heap-pinned `sendmsg` header, iovec, and address storage
    /// referencing `buf` and copying `addr`.
    ///
    /// Self-referential pointers (`hdr.msg_iov` and `hdr.msg_name`) are
    /// initialized strictly after `Box::into_raw` through raw field
    /// projections (`ptr::addr_of_mut!`) so moving the `Box` never invalidates
    /// them under Stacked Borrows or Tree Borrows.
    ///
    /// # Safety
    ///
    /// - `libc::msghdr` is a plain C-ABI struct for which all-zero bytes are
    ///   valid, so `std::mem::zeroed()` is sound; `storage.addr` is
    ///   `MaybeUninit<libc::sockaddr_storage>` initialized via
    ///   `MaybeUninit::zeroed()`.
    /// - When `addr_len > 0`, `addr.as_ptr()` is valid for reads of `addr_len`
    ///   bytes by the [`SockaddrLike`](nix::sys::socket::SockaddrLike)
    ///   contract, `storage.addr` is a freshly allocated distinct
    ///   `MaybeUninit<libc::sockaddr_storage>` whose size is checked to be
    ///   `>= addr_len`, and copying as `MaybeUninit<u8>` into `MaybeUninit`
    ///   storage soundly preserves any uninitialized padding bytes from `addr`.
    /// - `raw` comes directly from `Box::into_raw`, so projecting and writing
    ///   its `hdr` fields and constructing `NonNull::new_unchecked(raw)` are
    ///   sound.
    pub(crate) fn new(buf: DmaBuffer, addr: impl nix::sys::socket::SockaddrLike) -> Self {
        let addr_len = addr.len();
        assert!(
            addr_len as usize <= std::mem::size_of::<libc::sockaddr_storage>(),
            "socket address length {addr_len} exceeds sockaddr_storage"
        );
        let mut storage = Box::new(SendMsgInner {
            hdr: unsafe { std::mem::zeroed() },
            iov: libc::iovec {
                iov_base: buf.as_ptr() as *mut libc::c_void,
                iov_len: buf.len(),
            },
            addr: MaybeUninit::zeroed(),
        });
        if addr_len > 0 {
            unsafe {
                ptr::copy_nonoverlapping(
                    addr.as_ptr().cast::<MaybeUninit<u8>>(),
                    storage.addr.as_mut_ptr().cast::<MaybeUninit<u8>>(),
                    addr_len as usize,
                );
            }
        }
        let raw = Box::into_raw(storage);
        unsafe {
            let hdr = ptr::addr_of_mut!((*raw).hdr);
            let iov = ptr::addr_of_mut!((*raw).iov);
            let name = ptr::addr_of_mut!((*raw).addr);
            ptr::addr_of_mut!((*hdr).msg_iov).write(iov);
            ptr::addr_of_mut!((*hdr).msg_iovlen).write(1);
            ptr::addr_of_mut!((*hdr).msg_name).write(name.cast::<libc::c_void>());
            ptr::addr_of_mut!((*hdr).msg_namelen).write(addr_len);
        }
        let ptr = unsafe { NonNull::new_unchecked(raw) };
        Self { ptr, _buf: buf }
    }

    /// Returns the raw pointer to the heap-pinned `libc::msghdr` for
    /// submission to `io_uring`.
    ///
    /// # Safety
    ///
    /// `self.ptr` points to a live, properly aligned `SendMsgInner` allocation
    /// owned exclusively by `self` until `Drop`.
    pub(crate) fn as_msghdr_ptr(&self) -> *const libc::msghdr {
        let raw = self.ptr.as_ptr();
        unsafe { ptr::addr_of!((*raw).hdr) }
    }
}

impl fmt::Debug for SendMsgStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SendMsgStorage")
            .field("ptr", &self.ptr)
            .field("buf_len", &self._buf.len())
            .finish()
    }
}

impl Drop for SendMsgStorage {
    /// Frees the heap-pinned `SendMsgInner` owned by this [`SendMsgStorage`].
    ///
    /// # Safety
    ///
    /// `self.ptr` was produced by `Box::into_raw` in [`SendMsgStorage::new`]
    /// and is never aliased or freed elsewhere; [`SendMsgStorage`] is only
    /// dropped after its owning [`Source`](super::Source) has retired from the
    /// kernel (or was cancelled prior to submission, or after ring teardown).
    fn drop(&mut self) {
        unsafe {
            drop(Box::from_raw(self.ptr.as_ptr()));
        }
    }
}

/// Heap-resident `msghdr`, `iovec`, and peer `sockaddr_storage` output buffer
/// for an in-flight `IORING_OP_RECVMSG` submission.
#[repr(C)]
struct RecvMsgInner {
    hdr: libc::msghdr,
    iov: libc::iovec,
    msg_name: MaybeUninit<nix::sys::socket::sockaddr_storage>,
}

/// Heap-pinned storage for an in-flight `IORING_OP_RECVMSG` submission.
///
/// Isolating `msghdr`, `iovec`, and `sockaddr_storage` behind a single
/// `NonNull<RecvMsgInner>` heap allocation prevents `RefCell<InnerSource>`
/// mutable borrows (waker updates, cancellation, and completion) from
/// invalidating kernel-accessed `msghdr` / `iovec` / `sockaddr_storage`
/// pointers while the kernel writes `msg_name` and `hdr.msg_namelen`.
pub(crate) struct RecvMsgStorage {
    ptr: NonNull<RecvMsgInner>,
}

impl RecvMsgStorage {
    /// Allocates heap-pinned `recvmsg` header, iovec, and peer address
    /// storage.
    ///
    /// # Safety
    ///
    /// `libc::msghdr` is a plain C-ABI struct for which all-zero bytes are
    /// valid, and `Box::into_raw` never returns null.
    pub(crate) fn new() -> Self {
        let raw = Box::into_raw(Box::new(RecvMsgInner {
            hdr: unsafe { std::mem::zeroed() },
            iov: libc::iovec {
                iov_base: ptr::null_mut(),
                iov_len: 0,
            },
            msg_name: MaybeUninit::uninit(),
        }));
        let ptr = unsafe { NonNull::new_unchecked(raw) };
        Self { ptr }
    }

    /// Binds the receive data buffer `(buf_ptr, buf_len)` and internal
    /// `iovec` / `msg_name` pointers into the heap-pinned `libc::msghdr`,
    /// returning the raw `*mut libc::msghdr` pointer for `IORING_OP_RECVMSG`.
    ///
    /// When `buf_len == 0`, `msg_iov` is left null with `msg_iovlen = 0` so no
    /// receive buffer allocation or user pointer is dereferenced by the kernel
    /// while `msg_name` still receives the peer address.
    ///
    /// All writes go through raw field projections (`ptr::addr_of_mut!`) from
    /// `self.ptr` so no intermediate `&mut RecvMsgInner` reference is formed.
    ///
    /// # Safety
    ///
    /// Must only be called once per [`RecvMsgStorage`] when no
    /// `IORING_OP_RECVMSG` SQE referencing this storage is currently in flight
    /// in the kernel; when `buf_len > 0`, the caller must keep
    /// `(buf_ptr, buf_len)` valid for kernel writes until the submitted SQE
    /// retires.
    pub(crate) unsafe fn prepare(&mut self, buf_ptr: *mut u8, buf_len: usize) -> *mut libc::msghdr {
        let raw = self.ptr.as_ptr();
        let hdr = ptr::addr_of_mut!((*raw).hdr);
        let iov = ptr::addr_of_mut!((*raw).iov);
        let msg_name = ptr::addr_of_mut!((*raw).msg_name);

        assert_eq!(
            ptr::addr_of!((*hdr).msg_namelen).read(),
            0,
            "RecvMsgStorage has already been prepared"
        );

        let msg_namelen =
            std::mem::size_of::<nix::sys::socket::sockaddr_storage>() as libc::socklen_t;
        ptr::addr_of_mut!((*hdr).msg_name).write(msg_name.cast::<libc::c_void>());
        ptr::addr_of_mut!((*hdr).msg_namelen).write(msg_namelen);
        if buf_len == 0 {
            ptr::addr_of_mut!((*iov).iov_base).write(ptr::null_mut());
            ptr::addr_of_mut!((*iov).iov_len).write(0);
            ptr::addr_of_mut!((*hdr).msg_iov).write(ptr::null_mut());
            ptr::addr_of_mut!((*hdr).msg_iovlen).write(0);
        } else {
            ptr::addr_of_mut!((*iov).iov_base).write(buf_ptr.cast::<libc::c_void>());
            ptr::addr_of_mut!((*iov).iov_len).write(buf_len);
            ptr::addr_of_mut!((*hdr).msg_iov).write(iov);
            ptr::addr_of_mut!((*hdr).msg_iovlen).write(1);
        }

        hdr
    }

    /// Returns the raw `*mut libc::msghdr` pointer without mutating fields,
    /// for Miri strict-provenance tests verifying `fill_sqe` output.
    ///
    /// # Safety
    ///
    /// `self.ptr` points to a live, properly aligned `RecvMsgInner` allocation
    /// owned exclusively by `self` until `Drop`.
    #[cfg(test)]
    pub(crate) fn as_msghdr_ptr(&self) -> *mut libc::msghdr {
        let raw = self.ptr.as_ptr();
        unsafe { ptr::addr_of_mut!((*raw).hdr) }
    }

    /// Converts the peer address written by the kernel into `T` after a
    /// successful `IORING_OP_RECVMSG` completion.
    ///
    /// # Safety
    ///
    /// Must only be called after the `IORING_OP_RECVMSG` SQE has retired with
    /// a successful completion (`Ok(_)`), guaranteeing that no concurrent
    /// kernel writes to `hdr.msg_namelen` or `msg_name` remain possible and
    /// that the kernel has initialized `msg_name[..hdr.msg_namelen]` with a
    /// valid socket address (or set `hdr.msg_namelen == 0` for an unnamed
    /// peer). A failed receive can retire without writing `msg_name` or
    /// updating `hdr.msg_namelen`, so retirement alone is insufficient.
    pub(crate) unsafe fn into_sockaddr<T: nix::sys::socket::SockaddrLike>(self) -> io::Result<T> {
        let raw = self.ptr.as_ptr();
        let namelen = ptr::addr_of!((*raw).hdr.msg_namelen).read() as usize;
        let msg_name = ptr::addr_of!((*raw).msg_name).read();
        crate::sys::ssptr_to_sockaddr(msg_name, namelen)
    }
}

impl fmt::Debug for RecvMsgStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecvMsgStorage")
            .field("ptr", &self.ptr)
            .finish()
    }
}

impl Drop for RecvMsgStorage {
    /// Frees the heap-pinned `RecvMsgInner` owned by this [`RecvMsgStorage`].
    ///
    /// # Safety
    ///
    /// `self.ptr` was produced by `Box::into_raw` in [`RecvMsgStorage::new`]
    /// and is never aliased or freed elsewhere; [`RecvMsgStorage`] is only
    /// dropped after its owning [`Source`](super::Source) has retired from the
    /// kernel (or was cancelled prior to submission, or after ring teardown).
    fn drop(&mut self) {
        unsafe {
            drop(Box::from_raw(self.ptr.as_ptr()));
        }
    }
}

/// Heap-pinned 8-byte counter buffer for `eventfd` `IORING_OP_READ`
/// submissions used by [`SourceType::ForeignNotifier`].
///
/// Storing the counter behind `NonNull<u64>` keeps the raw write pointer
/// handed to `io_uring` valid across subsequent `&InnerSource` and
/// `&mut InnerSource` borrows (including toggling the `installed` flag in
/// `SleepableRing::install_eventfd` and on CQE retirement) under Stacked
/// Borrows and Tree Borrows.
pub(crate) struct EventFdBuffer {
    ptr: NonNull<u64>,
}

impl EventFdBuffer {
    /// Allocates a zero-initialized heap-pinned `u64` buffer for `eventfd`
    /// reads.
    ///
    /// # Safety
    ///
    /// `Box::into_raw` never returns a null pointer, so
    /// `NonNull::new_unchecked` is sound.
    pub(crate) fn new() -> Self {
        let raw = Box::into_raw(Box::new(0u64));
        let ptr = unsafe { NonNull::new_unchecked(raw) };
        Self { ptr }
    }

    /// Returns the raw byte pointer to the 8-byte `eventfd` counter for
    /// `IORING_OP_READ`, derived directly from `self.ptr` without forming
    /// intermediate `&u64` or `&mut u64` references.
    pub(crate) fn as_mut_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr().cast::<u8>()
    }
}

impl fmt::Debug for EventFdBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventFdBuffer")
            .field("ptr", &self.ptr)
            .finish()
    }
}

impl Drop for EventFdBuffer {
    /// Frees the heap-pinned `u64` buffer owned by this [`EventFdBuffer`].
    ///
    /// # Safety
    ///
    /// `self.ptr` was produced by `Box::into_raw` in [`EventFdBuffer::new`]
    /// and is never aliased or freed elsewhere. `Reactor` drops all `IoUring`
    /// instances before `eventfd_src` and `source_map`, guaranteeing the
    /// kernel can no longer write through `self.ptr` when this runs.
    fn drop(&mut self) {
        unsafe {
            drop(Box::from_raw(self.ptr.as_ptr()));
        }
    }
}

/// Heap-pinned [`Statx`] output buffer for `IORING_OP_STATX` submissions.
///
/// Storing the output buffer behind `NonNull<Statx>` isolates kernel-written
/// metadata bytes from `RefCell<InnerSource>` borrows and `Debug` formatting
/// while the `statx` SQE is in flight under Stacked Borrows and Tree Borrows.
pub(crate) struct StatxStorage {
    ptr: NonNull<Statx>,
}

impl StatxStorage {
    /// Allocates a zero-initialized heap-pinned [`Statx`] buffer.
    ///
    /// # Safety
    ///
    /// [`Statx`] is a plain C-ABI struct for which all-zero bytes are a valid
    /// bit pattern, so `MaybeUninit::<Statx>::zeroed().assume_init()` is sound,
    /// and `Box::into_raw` never returns a null pointer.
    pub(crate) fn new() -> Self {
        let statx = unsafe { MaybeUninit::<Statx>::zeroed().assume_init() };
        let raw = Box::into_raw(Box::new(statx));
        let ptr = unsafe { NonNull::new_unchecked(raw) };
        Self { ptr }
    }

    /// Returns the raw `*mut Statx` pointer for `IORING_OP_STATX`, derived
    /// directly from `self.ptr` without forming intermediate references.
    pub(crate) fn as_mut_ptr(&self) -> *mut Statx {
        self.ptr.as_ptr()
    }

    /// Consumes this [`StatxStorage`] and returns the [`Statx`] populated by
    /// the kernel after the `IORING_OP_STATX` SQE has retired.
    ///
    /// # Safety
    ///
    /// Must only be called after the `IORING_OP_STATX` SQE has retired from
    /// the kernel so no concurrent kernel writes to `self.ptr` remain
    /// possible.
    pub(crate) unsafe fn into_statx(self) -> Statx {
        let raw = self.ptr.as_ptr();
        std::mem::forget(self);
        *Box::from_raw(raw)
    }
}

impl fmt::Debug for StatxStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StatxStorage")
            .field("ptr", &self.ptr)
            .finish()
    }
}

impl Drop for StatxStorage {
    /// Frees the heap-pinned [`Statx`] owned by this [`StatxStorage`].
    ///
    /// # Safety
    ///
    /// `self.ptr` was produced by `Box::into_raw` in [`StatxStorage::new`] and
    /// is never aliased or freed elsewhere; [`StatxStorage`] is only dropped
    /// after its owning [`Source`](super::Source) has retired from the kernel
    /// (or was cancelled prior to submission, or after ring teardown).
    fn drop(&mut self) {
        unsafe {
            drop(Box::from_raw(self.ptr.as_ptr()));
        }
    }
}

/// A heap-allocated C-ABI `__kernel_timespec` stored inline inside a single
/// [`Rc`] allocation whose raw pointer remains valid across
/// `RefCell<InnerSource>` borrows for the entire lifetime of an in-flight
/// `IORING_OP_LINK_TIMEOUT` or `IORING_OP_TIMEOUT` submission.
///
/// Storing the timespec inline in `Rc<KernelTimespec>` requires only one heap
/// allocation, derives its raw pointer via [`Rc::as_ptr`] (preventing Stacked
/// Borrows / Tree Borrows retagging when `InnerSource` is borrowed mutably
/// while the kernel still holds the timespec pointer), allows cheap cloning
/// into `SourceMap::link_timeouts`, and preserves niche optimization for
/// `Option<PinnedTimespec>` and `TimeoutSpec`.
#[derive(Clone)]
pub(crate) struct PinnedTimespec(Rc<KernelTimespec>);

impl PinnedTimespec {
    /// Allocates a heap-pinned [`KernelTimespec`] initialized from `ts` inside
    /// a single reference-counted allocation.
    pub(crate) fn new(ts: TimeSpec64) -> Self {
        Self(Rc::new(ts.raw()))
    }

    /// Allocates a heap-pinned [`KernelTimespec`] from `dur`, saturating to
    /// [`TimeSpec64::MAX`] if `dur` exceeds what `__kernel_timespec` can
    /// represent.
    pub(crate) fn from_duration(dur: Duration) -> Self {
        Self::new(TimeSpec64::from_duration_saturating(dur))
    }

    /// Returns the raw pointer to the heap-pinned [`KernelTimespec`] for
    /// submission to `io_uring`.
    ///
    /// Because the pointer is derived directly from [`Rc::as_ptr`] rather than
    /// from a `&RefCell<InnerSource>` borrow, later `&mut InnerSource` borrows
    /// do not invalidate its provenance. While an SQE references this pointer,
    /// ownership is retained until the kernel can no longer read it:
    /// - For standalone `IORING_OP_TIMEOUT` (`TimeoutSpec::Pinned`),
    ///   `SourceMap` retains the owning [`Source`](super::Source) until its
    ///   completion CQE is reaped (or cancelled before submission / ring
    ///   teardown).
    /// - For `IORING_OP_LINK_TIMEOUT`, `SourceMap` retains its own cloned
    ///   [`PinnedTimespec`] keyed by the timeout SQE's tagged `user_data` until
    ///   the `LinkTimeout`'s own CQE is reaped (or a cancelled chain is drained
    ///   before submission, or ring teardown drops all `IoUring` instances
    ///   strictly before `SourceMap`).
    pub(crate) fn as_raw_ptr(&self) -> *const KernelTimespec {
        Rc::as_ptr(&self.0)
    }

    /// Reads the stored timespec value as a [`Duration`].
    pub(crate) fn as_duration(&self) -> Duration {
        let raw = *self.0;
        Duration::new(raw.tv_sec as u64, raw.tv_nsec as u32)
    }
}

impl fmt::Debug for PinnedTimespec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.as_duration(), f)
    }
}

impl From<&PinnedTimespec> for Duration {
    fn from(ts: &PinnedTimespec) -> Self {
        ts.as_duration()
    }
}

impl From<PinnedTimespec> for Duration {
    fn from(ts: PinnedTimespec) -> Self {
        ts.as_duration()
    }
}

/// Static `TimeSpec64::MAX` backing [`TimeoutSpec::Max`] so unbounded
/// throughput preemption timers incur zero heap allocation and carry stable
/// `'static` provenance across `RefCell<InnerSource>` borrows.
static MAX_KERNEL_TIMESPEC: KernelTimespec = TimeSpec64::MAX.raw();

/// Timespec storage for `IORING_OP_TIMEOUT` sources.
///
/// Finite durations are heap-pinned via [`PinnedTimespec`] so `&mut
/// InnerSource` borrows during submission, polling, cancellation, or
/// completion never invalidate the pointer handed to the kernel. Unbounded
/// (`TimeSpec64::MAX`) timers point to [`MAX_KERNEL_TIMESPEC`] with zero heap
/// allocation.
pub(crate) enum TimeoutSpec {
    Pinned(PinnedTimespec),
    Max,
}

impl TimeoutSpec {
    /// Creates a [`TimeoutSpec`] from `dur`, using the zero-allocation
    /// [`TimeoutSpec::Max`] variant when `dur` saturates to
    /// [`TimeSpec64::MAX`].
    pub(crate) fn from_duration(dur: Duration) -> Self {
        match TimeSpec64::try_from(dur) {
            Ok(ts) => Self::Pinned(PinnedTimespec::new(ts)),
            Err(_) => Self::Max,
        }
    }

    /// Returns the raw pointer to the underlying [`KernelTimespec`] for
    /// submission to `io_uring`.
    pub(crate) fn as_raw_ptr(&self) -> *const KernelTimespec {
        match self {
            Self::Pinned(ts) => ts.as_raw_ptr(),
            Self::Max => std::ptr::addr_of!(MAX_KERNEL_TIMESPEC),
        }
    }

    /// Returns the stored timeout duration.
    pub(crate) fn as_duration(&self) -> Duration {
        match self {
            Self::Pinned(ts) => ts.as_duration(),
            Self::Max => Duration::from(TimeSpec64::MAX),
        }
    }
}

impl fmt::Debug for TimeoutSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.as_duration(), f)
    }
}

impl From<&TimeoutSpec> for Duration {
    fn from(ts: &TimeoutSpec) -> Self {
        ts.as_duration()
    }
}

#[derive(Debug)]
/// Clippy is unhappy with some of the fields on these enums never being read,
/// but they are certainly used, and read by debug
#[allow(dead_code)]
pub(crate) enum SourceType {
    Write(PollableStatus, IoBuffer),
    Read(PollableStatus, Option<IoBuffer>),
    PollAdd,
    /// Persistent multishot `IORING_OP_POLL_ADD` (`IORING_POLL_ADD_MULTI`) for
    /// readiness-driven sockets, avoiding per-reply `Source` allocations and
    /// SQE submissions.
    PollMulti(PollMultiState),
    SockSend(DmaBuffer),
    SockRecv(Option<DmaBuffer>),
    /// A read into a stream's own receive buffer, held here until the
    /// completion arrives so the stream can be dropped mid-read.
    SockRecvInto(Option<crate::net::OwnedRxBuf>),
    RecvMulti(RecvMultiState),
    SockRecvMsg(Option<DmaBuffer>, RecvMsgStorage),
    SockSendMsg(SendMsgStorage),
    Open(NativePath),
    FdataSync,
    Fallocate,
    Truncate,
    Close,
    LinkRings,
    ForeignNotifier(EventFdBuffer, bool),
    Statx(StatxStorage),
    Timeout(TimeoutSpec, u32),
    /// A connect operation that optionally owns the connecting socket
    /// descriptor until the kernel retires the SQE, preventing synchronous
    /// `close(fd)` from racing with an in-flight `IORING_OP_CONNECT`.
    Connect(Option<OwnedFd>, ConnectAddr),
    Accept,
    Rename(NativePath, NativePath),
    CreateDir(NativePath),
    Remove(NativePath),
    BlockingFn,
    Invalid,
    CopyFileRange(RawFd, u64, usize),
    #[cfg(any(test, feature = "bench"))]
    Noop,
}

impl SourceType {
    /// Whether a successful completion is a new file descriptor, which must
    /// be closed if nobody is left to take it.
    pub(crate) fn creates_fd(&self) -> bool {
        matches!(self, SourceType::Open(_) | SourceType::Accept)
    }
}

/// Closes a descriptor the kernel created for an operation whose owner is
/// gone. Nothing else can hold it: only `collect_fd` hands one out, and it
/// never ran.
pub(crate) fn close_orphaned_fd(fd: usize) {
    drop(unsafe { OwnedFd::from_raw_fd(fd as RawFd) });
}

/// Mutable state of a persistent multishot poll (`IORING_POLL_ADD_MULTI`)
/// attached to a readiness-driven socket stream.
#[derive(Debug)]
pub(crate) struct PollMultiState {
    /// Incremented on every completion (`IORING_CQE_F_MORE` or final) so the
    /// owning stream can distinguish fresh readiness from an already-drained
    /// socket without a speculative `recvfrom`.
    pub(crate) ready_gen: u64,
    /// True while the multishot poll remains armed in the kernel.
    pub(crate) armed: bool,
}

impl PollMultiState {
    pub(crate) fn new() -> Self {
        Self {
            ready_gen: 0,
            armed: true,
        }
    }
}

/// One delivery of a multishot receive: `len` bytes spread over `bids` in
/// order, each buffer full but the last, of which the owner has already
/// taken `taken` and returned `bids[..returned_bids]` back to the ring. A
/// plain multishot delivers one buffer per completion; a bundled one as many
/// as the socket had data for. Not `Clone`: the bids are owed back to the
/// ring exactly once.
#[derive(Debug)]
pub(crate) struct Arrival {
    pub(crate) bids: smallvec::SmallVec<[u16; 8]>,
    pub(crate) len: usize,
    pub(crate) taken: usize,
    /// Index of the first buffer in `bids` not yet returned to the kernel ring.
    ///
    /// Always satisfies `returned_bids <= taken / buffers.size()` while
    /// `taken < len`, so reading or peeking from `taken` never touches a
    /// returned buffer.
    pub(crate) returned_bids: usize,
    /// Cached exclusive end index in `bids` of the contiguous buffer run
    /// covering the last [`contiguous_prefix`](Self::contiguous_prefix) call,
    /// or `0` when no run has been scanned yet.
    ///
    /// Because `taken` only advances monotonically, any subsequent start index
    /// `start < contig_run_end` shares the exact same contiguous run ending at
    /// `contig_run_end - 1` without rescanning `bids`.
    pub(crate) contig_run_end: usize,
}

impl Arrival {
    /// Copies up to `out.len()` bytes starting `from` bytes into the
    /// arrival, across buffer boundaries, into an uninitialized destination
    /// slice and returns how many bytes were initialized.
    ///
    /// Never writes uninitialized bytes into `out`; only `out[..done]` is
    /// written, using initialized bytes from still-lent kernel buffers.
    pub(crate) fn copy_to_uninit(
        &self,
        buffers: &crate::sys::ProvidedBuffers,
        from: usize,
        out: &mut [MaybeUninit<u8>],
    ) -> usize {
        let size = buffers.size();
        let mut done = 0;
        let mut at = from;
        while at < self.len && done < out.len() {
            let (which, offset) = (at / size, at % size);
            assert!(
                which >= self.returned_bids,
                "reading from a buffer already returned to the kernel"
            );
            let in_buffer = (self.len - at).min(size - offset).min(out.len() - done);
            let bytes = &buffers.bytes(self.bids[which], offset + in_buffer)[offset..];
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    out.as_mut_ptr().add(done).cast::<u8>(),
                    in_buffer,
                );
            }
            done += in_buffer;
            at += in_buffer;
        }
        done
    }

    /// Copies up to `out.len()` bytes starting `from` bytes into the
    /// arrival, across buffer boundaries, and returns how many.
    ///
    /// Sound to delegate to [`copy_to_uninit`](Self::copy_to_uninit) because
    /// `copy_to_uninit` only writes initialized bytes into `out[..done]` and
    /// never writes uninitialized bytes.
    pub(crate) fn copy_to(
        &self,
        buffers: &crate::sys::ProvidedBuffers,
        from: usize,
        out: &mut [u8],
    ) -> usize {
        let out_uninit = unsafe {
            std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<MaybeUninit<u8>>(), out.len())
        };
        self.copy_to_uninit(buffers, from, out_uninit)
    }

    /// Scans from `start` through `last_which` for the inclusive end index of
    /// the longest adjacent buffer-id run (`bids[k] + 1 == bids[k + 1]`,
    /// without wrapping past `u16::MAX`).
    fn scan_contiguous_run_end(bids: &[u16], start: usize, last_which: usize) -> usize {
        let mut end = start;
        while end < last_which && bids[end].checked_add(1) == Some(bids[end + 1]) {
            end += 1;
        }
        end
    }

    /// Returns the inclusive end index in `self.bids` of the longest
    /// contiguous buffer-id run starting at `start` (bounded by `last_which`),
    /// reusing [`Self::contig_run_end`] when `start` falls inside the cached
    /// run and rescanning only once `start` advances past it.
    ///
    /// On each cache miss, validates once that every buffer in the newly
    /// discovered run `start..=end` is in bounds and currently lent in
    /// `buffers`, keeping subsequent cache hits O(1).
    fn contiguous_run_end(
        &mut self,
        buffers: &crate::sys::ProvidedBuffers,
        start: usize,
        last_which: usize,
    ) -> usize {
        if start < self.contig_run_end {
            let end = self.contig_run_end - 1;
            assert!(end <= last_which);
            return end;
        }
        let end = Self::scan_contiguous_run_end(&self.bids, start, last_which);
        assert!(
            self.bids[start..=end]
                .iter()
                .all(|&bid| buffers.is_lent_valid(bid)),
            "contiguous run contains an out-of-range or unlent buffer"
        );
        self.contig_run_end = end + 1;
        end
    }

    /// Returns the raw pointer and byte length of the longest physically
    /// contiguous unread prefix starting at `self.taken` inside `buffers`.
    ///
    /// Caller must ensure `self.taken < self.len`. All buffers before the last
    /// buffer of an arrival are full (`buffers.size()` bytes), so adjacent
    /// buffer ids (`bids[k] + 1 == bids[k + 1]`) form one contiguous byte run
    /// inside `ProvidedBuffers::memory`.
    pub(crate) fn contiguous_prefix(
        &mut self,
        buffers: &crate::sys::ProvidedBuffers,
    ) -> (*const u8, usize) {
        assert!(self.taken < self.len);
        let size = buffers.size();
        let start = self.taken / size;
        let offset = self.taken % size;
        let last_which = (self.len - 1) / size;
        assert!(
            start >= self.returned_bids,
            "slicing a buffer already returned to the kernel"
        );
        assert!(last_which < self.bids.len());

        let end = self.contiguous_run_end(buffers, start, last_which);
        let end_offset_in_arrival = if end == last_which {
            self.len
        } else {
            (end + 1) * size
        };
        let contig_len = end_offset_in_arrival - self.taken;
        let ptr = buffers.contiguous_ptr(
            self.bids[start],
            offset,
            contig_len,
            &self.bids[start..=end],
        );
        (ptr, contig_len)
    }

    /// Returns every buffer in `self.bids` now completely behind `self.taken`
    /// (or all remaining buffers once `self.taken >= self.len`) back to the
    /// ring. Returns `true` if at least one buffer was given back.
    pub(crate) fn return_consumed_bids(
        &mut self,
        buffers: &mut crate::sys::ProvidedBuffers,
    ) -> bool {
        let done_bufs = if self.taken >= self.len {
            self.bids.len()
        } else {
            self.taken / buffers.size()
        };
        let mut returned = false;
        while self.returned_bids < done_bufs {
            buffers.give_back(self.bids[self.returned_bids]);
            self.returned_bids += 1;
            returned = true;
        }
        returned
    }
}

/// What a multishot receive has delivered and not yet handed over.
///
/// One request, many completions: each arrival lands in a buffer the kernel
/// picked from the executor's ring and is queued here as the buffer's id and
/// the byte count. The owner takes them in order and gives each buffer back.
/// Anything still queued when the state is dropped goes back by itself.
///
/// # Safety invariant
///
/// Nothing outside the owning stream may give back buffers held in `ready`
/// while this source is live (only the owning stream drains/consumes `ready`
/// or drops this state). Zero-copy `poll_fill_buf` slices outlive the
/// `RefCell` borrows of this state and `buffers`, relying on `&mut self` of
/// the owning stream to prevent any buffer in `ready` from being returned to
/// the kernel while a slice is borrowed.
#[derive(Debug)]
pub(crate) struct RecvMultiState {
    pub(crate) ready: std::collections::VecDeque<Arrival>,
    /// Cached sum of `a.len - a.taken` across `ready`, maintained in O(1)
    /// across arrivals and consumption so burst reaping stays linear.
    pub(crate) queued_bytes: usize,
    /// Whether the kernel still holds the request. Cleared by the completion
    /// that carries no `MORE` flag, which is also the one that retires the
    /// source and stores its result.
    pub(crate) armed: bool,
    /// Whether the request was armed as a bundle, so a completion may span
    /// several buffers.
    pub(crate) bundled: bool,
    /// The most bytes the queue may hold before the request is cancelled,
    /// so a connection nobody reads does not drain the executor's buffers
    /// for every other connection: once the request is cancelled the kernel
    /// stops taking its socket, the socket fills, and the peer's window
    /// closes, which is backpressure where it belongs. The owner re-arms
    /// when it drains the queue.
    ///
    /// Checked as completions are reaped, so it bounds the queue only
    /// between visits to the ring. Whatever the kernel takes in one visit
    /// lands before the check: after the executor stalls with data waiting
    /// in the socket, that is as many buffers as the data needs, up to the
    /// whole pool.
    pub(crate) ceiling: usize,
    /// Whether the request was cancelled for exceeding the ceiling; one
    /// cancellation per request.
    pub(crate) throttled: bool,
    /// Whether this source's over-ceiling arrival was deferred while a
    /// waiting reader was woken and must be rechecked after woken tasks have
    /// had a turn to drain.
    pub(crate) pending_throttle_check: bool,
    /// Socket-ring throttle epoch in which a waiting reader was last woken on
    /// this source (`0` when no reader has been woken yet). Lets a later
    /// over-ceiling completion in the same epoch defer its throttle check even
    /// after an earlier under-ceiling completion already popped the waiter.
    pub(crate) woken_epoch: u64,
    pub(crate) buffers: Rc<RefCell<crate::sys::ProvidedBuffers>>,
}

impl RecvMultiState {
    pub(crate) fn new(
        buffers: Rc<RefCell<crate::sys::ProvidedBuffers>>,
        bundled: bool,
        ceiling: usize,
    ) -> Self {
        RecvMultiState {
            ready: Default::default(),
            queued_bytes: 0,
            armed: true,
            bundled,
            ceiling,
            throttled: false,
            pending_throttle_check: false,
            woken_epoch: 0,
            buffers,
        }
    }

    /// Bytes queued and not yet taken by the owner.
    pub(crate) fn queued(&self) -> usize {
        debug_assert_eq!(
            self.queued_bytes,
            self.ready.iter().map(|a| a.len - a.taken).sum::<usize>()
        );
        self.queued_bytes
    }

    /// Pops any empty front arrivals (`taken >= len`, including zero-byte
    /// completions that still hold a buffer) from `ready` and returns their
    /// unreturned buffers to `buffers`. Returns `true` if any buffer was given
    /// back.
    pub(crate) fn pop_empty_front(
        ready: &mut std::collections::VecDeque<Arrival>,
        buffers: &mut crate::sys::ProvidedBuffers,
    ) -> bool {
        let mut returned = false;
        while ready
            .front()
            .is_some_and(|arrival| arrival.taken >= arrival.len)
        {
            let mut arrival = ready.pop_front().unwrap();
            if arrival.return_consumed_bids(buffers) {
                returned = true;
            }
        }
        returned
    }
}

impl Drop for RecvMultiState {
    fn drop(&mut self) {
        if self.ready.is_empty() {
            return;
        }
        let mut buffers = self.buffers.borrow_mut();
        let mut returned_any = false;
        for arrival in self.ready.drain(..) {
            for &bid in &arrival.bids[arrival.returned_bids..] {
                buffers.give_back(bid);
                returned_any = true;
            }
        }
        self.queued_bytes = 0;
        if returned_any {
            buffers.publish();
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
pub(crate) enum EnqueuedStatus {
    Enqueued,
    Canceled,
    Dispatched,
}

#[derive(Clone)]
pub struct EnqueuedSource {
    pub(crate) id: SourceId,
    pub(crate) queue: ReactorQueue,
    pub(crate) status: EnqueuedStatus,
}

pub(crate) type StatsCollectionFn = fn(&io::Result<usize>, &mut RingIoStats, waiters: u64) -> ();
pub(crate) type LatencyCollectionFn =
    fn(std::time::Duration, std::time::Duration, std::time::Duration, &mut RingIoStats) -> ();

#[derive(Copy, Clone)]
pub(crate) struct StatsCollection {
    /// fulfilled runs when the source exits the reactor
    pub(crate) fulfilled: Option<StatsCollectionFn>,

    /// reused runs when a fulfilled source is reused by another consumer
    pub(crate) reused: Option<StatsCollectionFn>,

    /// Called when a result is first consumed. It collects the time
    /// it took for user code to consume the result of a fulfilled source.
    /// This is called once, even if the source is reused multiple time.
    pub(crate) latency: Option<LatencyCollectionFn>,
}

/// A registered source of I/O events.
pub(crate) struct InnerSource {
    /// Raw file descriptor on Unix platforms.
    pub(crate) raw: RawFd,

    /// Tasks interested in events on this source.
    pub(crate) wakers: Wakers,

    pub(crate) source_type: SourceType,

    /// Whether blocking I/O completion should wake a latency-sensitive executor.
    pub(crate) latency_sensitive: bool,

    pub(crate) timeout: Option<PinnedTimespec>,

    pub(crate) enqueued: Option<EnqueuedSource>,

    pub(crate) stats_collection: Option<&'static StatsCollection>,

    pub(crate) task_queue: Option<TaskQueueHandle>,
}

impl InnerSource {
    pub(crate) fn update_source_type(&mut self, source_type: SourceType) -> SourceType {
        std::mem::replace(&mut self.source_type, source_type)
    }
}

impl fmt::Debug for InnerSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InnerSource")
            .field("raw", &self.raw)
            .field("wakers", &self.wakers)
            .field("source_type", &self.source_type)
            .field("latency_sensitive", &self.latency_sensitive)
            .finish()
    }
}

#[derive(Debug)]
pub struct Source {
    pub(crate) inner: Pin<Rc<RefCell<InnerSource>>>,
}

impl Source {
    /// Registers an I/O source in the reactor.
    pub(crate) fn new(
        ioreq: IoRequirements,
        raw: RawFd,
        source_type: SourceType,
        stats_collection: Option<&'static StatsCollection>,
        task_queue: Option<TaskQueueHandle>,
    ) -> Source {
        Source {
            inner: Rc::pin(RefCell::new(InnerSource {
                raw,
                wakers: Wakers::new(),
                source_type,
                latency_sensitive: matches!(ioreq.latency_req, crate::Latency::Matters(_)),
                enqueued: None,
                timeout: None,
                stats_collection,
                task_queue,
            })),
        }
    }

    /// Configures a linked timeout duration for this source, returning any
    /// previously configured duration.
    ///
    /// Panics if the source is currently enqueued so `InnerSource::timeout`
    /// stays synchronized with whether a linked timeout was queued (and
    /// whether `ECANCELED` should be transmuted to `ETIMEDOUT`). Any
    /// previously queued `IORING_OP_LINK_TIMEOUT` keeps its own cloned
    /// [`PinnedTimespec`] in `SourceMap` until its own CQE retires, so
    /// re-calling `set_timeout` after the main operation completes cannot free
    /// an in-flight timespec.
    pub(crate) fn set_timeout(&self, d: Duration) -> Option<Duration> {
        let mut inner = self.inner.borrow_mut();
        assert!(
            inner.enqueued.is_none(),
            "cannot modify timeout while source is enqueued"
        );
        let old = inner.timeout.replace(PinnedTimespec::from_duration(d));
        old.map(|ts| ts.as_duration())
    }

    /// Returns a cloned handle to this source's heap-pinned linked timeout
    /// timespec, if one is configured.
    pub(super) fn timeout_pinned(&self) -> Option<PinnedTimespec> {
        self.inner.borrow().timeout.clone()
    }

    pub(crate) fn source_type(&self) -> Ref<'_, SourceType> {
        Ref::map(self.inner.borrow(), |x| &x.source_type)
    }

    pub(crate) fn source_type_mut(&self) -> RefMut<'_, SourceType> {
        RefMut::map(self.inner.borrow_mut(), |x| &mut x.source_type)
    }

    pub(crate) fn extract_source_type(self) -> SourceType {
        self.inner
            .borrow_mut()
            .update_source_type(SourceType::Invalid)
    }

    pub(crate) fn extract_buffer(self) -> IoBuffer {
        let stype = self.extract_source_type();
        match stype {
            SourceType::Read(_, Some(buffer)) => buffer,
            SourceType::Write(_, buffer) => buffer,
            x => panic!("Could not extract buffer. Source: {:?}", x),
        }
    }

    /// Extracts the completed [`Statx`] metadata after an `IORING_OP_STATX`
    /// source has retired successfully.
    ///
    /// # Panics
    ///
    /// Panics if the source is still enqueued in a ring or has not completed
    /// with `Ok(_)`.
    ///
    /// # Safety
    ///
    /// Asserting `inner.enqueued.is_none()` and
    /// `matches!(inner.wakers.result, Some(Ok(_)))` proves the kernel has
    /// retired the `IORING_OP_STATX` SQE before [`StatxStorage::into_statx`]
    /// reads and frees the `Statx` buffer.
    pub(crate) fn extract_statx(self) -> Result<Statx, GlommioError<()>> {
        let stype = {
            let mut inner = self.inner.borrow_mut();
            assert!(
                inner.enqueued.is_none(),
                "cannot extract statx while operation is still in flight"
            );
            assert!(
                matches!(inner.wakers.result, Some(Ok(_))),
                "cannot extract statx from an incomplete or failed statx source"
            );
            inner.update_source_type(SourceType::Invalid)
        };
        match stype {
            SourceType::Statx(storage) => Ok(unsafe { storage.into_statx() }),
            src => Err(GlommioError::ReactorError(
                ReactorErrorKind::IncorrectSourceType(format!("{src:?}")),
            )),
        }
    }

    /// Takes ownership of the connected socket descriptor after an owned
    /// `IORING_OP_CONNECT` has retired successfully.
    ///
    /// # Panics
    ///
    /// Panics if the source is still enqueued in a ring, has not completed
    /// with `Ok(_)`, is not a `Connect` source, or has no owned descriptor
    /// attached.
    pub(crate) fn take_connect_fd(&self) -> OwnedFd {
        let mut inner = self.inner.borrow_mut();
        assert!(
            inner.enqueued.is_none(),
            "cannot take connect fd while operation is still in flight"
        );
        assert!(
            matches!(inner.wakers.result, Some(Ok(_))),
            "cannot take connect fd from an incomplete or failed connect source"
        );
        match &mut inner.source_type {
            SourceType::Connect(fd, _) => fd
                .take()
                .expect("connect source has no owned file descriptor"),
            other => panic!("expected Connect source type, found {other:?}"),
        }
    }

    pub(crate) fn buffer(&self) -> Ref<'_, IoBuffer> {
        Ref::map(self.source_type(), |stype| match stype {
            SourceType::Read(_, Some(buffer)) => buffer,
            SourceType::Write(_, buffer) => buffer,
            x => panic!("Could not extract buffer. Source: {:?}", x),
        })
    }

    /// Whether this I/O source has completed with an error. Unlike
    /// [`result`](Self::result), it records no latency.
    pub(crate) fn has_failed(&self) -> bool {
        matches!(self.inner.borrow().wakers.result, Some(Err(_)))
    }

    /// Returns the owning ring's submission queue if this source currently
    /// holds a dispatched request in the kernel (which retains a kernel
    /// `struct file` reference until its cancellation is submitted).
    pub(crate) fn dispatched_queue(&self) -> Option<ReactorQueue> {
        let inner = self.inner.borrow();
        match inner.enqueued.as_ref() {
            Some(EnqueuedSource {
                queue,
                status: EnqueuedStatus::Dispatched,
                ..
            }) => Some(Rc::clone(queue)),
            _ => None,
        }
    }

    /// Whether this source currently holds a dispatched `PollMulti` request in
    /// the kernel (which retains a kernel `struct file` reference until its
    /// cancellation is submitted).
    #[cfg(test)]
    pub(crate) fn is_dispatched_poll_multi(&self) -> bool {
        let inner = self.inner.borrow();
        matches!(inner.source_type, SourceType::PollMulti(_))
            && matches!(
                inner.enqueued.as_ref().map(|e| e.status),
                Some(EnqueuedStatus::Dispatched)
            )
    }

    /// Drops any registered waiters without waking them. Used when a stream
    /// disarms or drops a source whose previous polling future can no longer
    /// observe completion.
    pub(crate) fn clear_waiters(&self) {
        let waiters = self.inner.borrow_mut().wakers.take_waiters();
        drop(waiters);
    }

    /// Returns the result of this I/O source, if it has completed.
    ///
    /// If a scheduler latency collection function is present, invoke it once.
    pub(crate) fn result(&self) -> Option<io::Result<usize>> {
        self.result_taken_by(None)
    }

    /// As [`result`](Self::result), for a consumer that shares this source
    /// from the task queue of index `sharer`. The latency goes to that queue,
    /// and to the one that issued the source if there is none.
    pub(crate) fn result_taken_by(&self, sharer: Option<usize>) -> Option<io::Result<usize>> {
        let mut inner = self.inner.borrow_mut();
        let ret = inner
            .wakers
            .result
            .as_ref()
            .map(|x| OsResult::from(x).into());
        if ret.is_none() {
            return ret;
        }

        if let Some(Some(stat_fn)) = inner.stats_collection.as_ref().map(|x| x.latency) {
            if let Some(lat) = inner.wakers.timestamps() {
                drop(inner);
                let pre_lat = lat.submitted_at - lat.queued_at;
                let io_lat = lat.fulfilled_at - lat.submitted_at;
                let post_lat = lat.fulfilled_at.elapsed();

                crate::executor()
                    .reactor()
                    .sys
                    .record_latency(self, sharer, stat_fn, pre_lat, io_lat, post_lat);
            }
        }

        ret
    }

    /// Adds a single waiter to the list, replacing any waiter that may already
    /// exist. Should be used for single streams that map a future 1:1 to their I/O
    /// source
    ///
    /// The list can hold several waiters when the source is also waited on
    /// through [`add_waiter_unique`](Self::add_waiter_unique), by futures
    /// that only borrow the stream. A caller here has the stream to itself,
    /// so those futures were dropped before it got it, and their wakers go.
    pub(crate) fn add_waiter_single(&self, waker: &Waker) {
        let mut inner = self.inner.borrow_mut();
        let waiters = &mut inner.wakers.waiters;
        if waiters.len() == 1 && waiters[0].will_wake(waker) {
            return;
        }
        waiters.clear();
        waiters.push(waker.clone());
    }

    /// Adds a waiter unless one in the list already wakes the same task. For
    /// a source several tasks can wait on at once through a shared borrow,
    /// where each of them must be woken, and a future polled again must not
    /// add itself twice.
    pub(crate) fn add_waiter_unique(&self, waker: &Waker) {
        let mut inner = self.inner.borrow_mut();
        let waiters = &mut inner.wakers.waiters;
        if !waiters.iter().any(|w| w.will_wake(waker)) {
            waiters.push(waker.clone());
        }
    }

    /// Adds a waiter to the list. Useful for streams that have many futures waiting
    /// on a single I/O source
    pub(crate) fn add_waiter_many(&self, waker: Waker) {
        self.inner.borrow_mut().wakers.waiters.push(waker)
    }

    /// Takes all registered waiters from this source and wakes them after
    /// releasing the inner borrow.
    pub(crate) fn wake_waiters(&self) {
        let waiters = self.inner.borrow_mut().wakers.take_waiters();
        super::wake_all(waiters);
    }

    pub(super) fn is_installed(&self) -> Option<bool> {
        match &self.inner.borrow().source_type {
            SourceType::ForeignNotifier(_, installed) => Some(*installed),
            _ => None,
        }
    }

    pub(super) fn raw(&self) -> RawFd {
        self.inner.borrow().raw
    }

    pub(crate) fn task_queue(&self) -> Option<TaskQueueHandle> {
        self.inner.borrow().task_queue
    }

    pub(crate) fn stats_collection(&self) -> Option<&'static StatsCollection> {
        self.inner.borrow().stats_collection
    }

    pub(crate) async fn collect_rw(&self) -> io::Result<usize> {
        future::poll_fn(|cx| self.poll_collect_rw(cx)).await
    }

    /// Like [`collect_rw`](Self::collect_rw), for an operation that creates
    /// a file descriptor: the caller owns the one returned, and a source
    /// dropped without returning one closes it.
    pub(crate) async fn collect_fd(&self) -> io::Result<RawFd> {
        future::poll_fn(|cx| self.poll_collect_fd(cx)).await
    }

    /// Poll version of [`collect_fd`](Self::collect_fd).
    pub(crate) fn poll_collect_fd(&self, cx: &mut Context<'_>) -> Poll<io::Result<RawFd>> {
        let result = futures_lite::ready!(self.poll_collect_rw(cx));
        self.inner.borrow_mut().wakers.result = None;
        Poll::Ready(result.map(|fd| fd as RawFd))
    }

    /// Like [`poll_collect_fd`](Self::poll_collect_fd), for a source shared
    /// across multiple callers through `&self`. Each distinct task waker is
    /// registered once without displacing earlier tasks' wakers.
    pub(crate) fn poll_collect_fd_unique(&self, cx: &mut Context<'_>) -> Poll<io::Result<RawFd>> {
        if let Some(result) = self.result() {
            self.inner.borrow_mut().wakers.result = None;
            return Poll::Ready(result.map(|fd| fd as RawFd));
        }

        self.add_waiter_unique(cx.waker());
        Poll::Pending
    }

    /// Polls for completion of this source, registering at most one active
    /// waker so repeated polls or cancelled pollers do not accumulate stale
    /// wakers on a non-`Clone` source.
    pub(crate) fn poll_collect_rw(&self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if let Some(result) = self.result() {
            return Poll::Ready(result);
        }

        self.add_waiter_single(cx.waker());
        Poll::Pending
    }
}

impl Drop for Source {
    /// Drops the source and consumes its enqueue status:
    ///
    /// * If it was never submitted (`Enqueued`), it is safe to consume the source
    ///   here -- the kernel didn't see our buffers. Consuming the source signals
    ///   to the submit method that we are no longer interested in submitting
    ///   this. This should be cheaper than removing elements from the vector all
    ///   the time.
    /// * If it was dispatched (`Dispatched`) but is being cancelled, the kernel
    ///   might be using the buffers right now, so `consume_source` is delayed
    ///   until the corresponding event is consumed from the completion queue.
    ///   Marking it `Canceled` is not necessary, but useful for correctness.
    /// * A close is never cancelled: the descriptor is no longer owned by
    ///   anything else, so this is the last chance to close it.
    /// * A completed operation that created a descriptor nobody collected
    ///   closes it.
    fn drop(&mut self) {
        let mut inner = self.inner.borrow_mut();
        let InnerSource {
            enqueued,
            source_type,
            wakers,
            ..
        } = &mut *inner;
        match enqueued.as_mut() {
            Some(_) if matches!(source_type, SourceType::Close) => {}
            Some(EnqueuedSource { id, queue, status }) => match status {
                EnqueuedStatus::Enqueued => {
                    *status = EnqueuedStatus::Canceled;
                    if let SourceType::Connect(fd, _) = source_type {
                        drop(fd.take());
                    }
                }
                EnqueuedStatus::Dispatched => {
                    queue.borrow_mut().cancel_request(*id);
                    *status = EnqueuedStatus::Canceled;
                }
                EnqueuedStatus::Canceled => unreachable!(),
            },
            None if source_type.creates_fd() => {
                if let Some(Ok(fd)) = wakers.result.take() {
                    close_orphaned_fd(fd);
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Arrival, ConnectAddr, EventFdBuffer, PinnedTimespec, RecvMsgStorage, SendMsgStorage,
        Source, SourceType, StatxStorage, TimeoutSpec,
    };
    use crate::{
        sys::{DmaBuffer, ProvidedBuffers},
        IoRequirements,
    };
    use std::{
        net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
        time::Duration,
    };

    /// `Arrival::contiguous_run_end` caches the current contiguous run boundary
    /// across repeated short consumes within the run, validates lentness once
    /// per discovered run, rescans once `taken` advances past that boundary,
    /// respects `u16::MAX` non-wrapping boundaries, and rescans accurately when
    /// reads skip across runs.
    #[test]
    fn arrival_caches_contiguous_run_end_across_short_consumes() {
        let mut buffers = ProvidedBuffers::unregistered(32, 64);
        let _ = buffers.lend_for_probe(0, 32 * 64);

        let mut arrival = Arrival {
            bids: smallvec::smallvec![10, 11, 12, 13, 0, 1, 31, 0],
            len: 8 * 64 - 12,
            taken: 0,
            returned_bids: 0,
            contig_run_end: 0,
        };
        let last_which = (arrival.len - 1) / 64;
        assert_eq!(last_which, 7);

        assert_eq!(arrival.contiguous_run_end(&buffers, 0, last_which), 3);
        assert_eq!(arrival.contig_run_end, 4);

        for step in 0..4 {
            assert_eq!(arrival.contiguous_run_end(&buffers, step, last_which), 3);
            assert_eq!(arrival.contig_run_end, 4);
        }

        assert_eq!(arrival.contiguous_run_end(&buffers, 4, last_which), 5);
        assert_eq!(arrival.contig_run_end, 6);
        assert_eq!(arrival.contiguous_run_end(&buffers, 5, last_which), 5);
        assert_eq!(arrival.contig_run_end, 6);

        assert_eq!(arrival.contiguous_run_end(&buffers, 6, last_which), 6);
        assert_eq!(arrival.contig_run_end, 7);

        assert_eq!(arrival.contiguous_run_end(&buffers, 7, last_which), 7);
        assert_eq!(arrival.contig_run_end, 8);

        assert_eq!(Arrival::scan_contiguous_run_end(&[u16::MAX, 0], 0, 1), 0);

        let mut skipped = Arrival {
            bids: smallvec::smallvec![2, 3, 20, 21, 22],
            len: 5 * 64,
            taken: 0,
            returned_bids: 0,
            contig_run_end: 0,
        };
        assert_eq!(skipped.contiguous_run_end(&buffers, 0, 4), 1);
        assert_eq!(skipped.contig_run_end, 2);
        assert_eq!(skipped.contiguous_run_end(&buffers, 3, 4), 4);
        assert_eq!(skipped.contig_run_end, 5);
    }

    /// `Arrival::contiguous_run_end` panics on cache miss when an interior
    /// buffer in the discovered contiguous run is not lent.
    #[test]
    #[should_panic(expected = "contiguous run contains an out-of-range or unlent buffer")]
    fn arrival_contiguous_run_end_panics_on_unlent_interior_bid() {
        let mut buffers = ProvidedBuffers::unregistered(8, 64);
        let _ = buffers.lend_for_probe(0, 3 * 64);
        buffers.give_back(1);

        let mut arrival = Arrival {
            bids: smallvec::smallvec![0, 1, 2],
            len: 3 * 64,
            taken: 0,
            returned_bids: 0,
            contig_run_end: 0,
        };
        let _ = arrival.contiguous_run_end(&buffers, 0, 2);
    }

    /// `ConnectAddr`'s raw pointer stays valid under Stacked Borrows across
    /// later `RefCell<InnerSource>` mutable borrows (as happen during
    /// cancellation and completion while the kernel still reads the address).
    #[test]
    fn connect_addr_pointer_survives_inner_source_mutable_borrows() {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));
        let storage = nix::sys::socket::SockaddrStorage::from(addr);
        let expected_len = nix::sys::socket::SockaddrLike::len(&storage);
        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Connect(None, ConnectAddr::new(storage)),
            None,
            None,
        );

        let (ptr, len) = match &*source.source_type() {
            SourceType::Connect(_, connect_addr) => connect_addr.as_raw_parts(),
            other => panic!("unexpected source type: {other:?}"),
        };
        assert_eq!(len, expected_len);

        {
            let mut inner = source.inner.borrow_mut();
            inner.wakers.result = Some(Ok(0));
            if let SourceType::Connect(fd, _) = &mut inner.source_type {
                assert!(fd.is_none());
            }
        }

        let family = unsafe { (*ptr).sa_family };
        assert_eq!(i32::from(family), libc::AF_INET);
        let sin = unsafe { &*ptr.cast::<libc::sockaddr_in>() };
        assert_eq!(u16::from_be(sin.sin_port), 8080);
        assert_eq!(
            u32::from_be(sin.sin_addr.s_addr),
            u32::from(Ipv4Addr::LOCALHOST)
        );
    }

    /// `PinnedTimespec`'s raw pointer stays valid under Stacked Borrows and
    /// Tree Borrows across later `RefCell<InnerSource>` mutable borrows,
    /// `as_duration()` reads, `set_timeout` replacement, and `Source::drop`
    /// while a cloned `PinnedTimespec` is held, and preserves niche
    /// optimization for `Option<PinnedTimespec>` and `TimeoutSpec`.
    #[test]
    fn pinned_timespec_pointer_survives_inner_source_mutable_borrows() {
        assert_eq!(
            std::mem::size_of::<Option<PinnedTimespec>>(),
            std::mem::size_of::<usize>()
        );
        assert_eq!(
            std::mem::size_of::<TimeoutSpec>(),
            std::mem::size_of::<usize>()
        );

        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Invalid,
            None,
            None,
        );
        assert!(source.timeout_pinned().is_none());
        assert_eq!(source.set_timeout(Duration::from_millis(250)), None);
        assert_eq!(
            source.set_timeout(Duration::new(60, 123_456_789)),
            Some(Duration::from_millis(250))
        );

        let held = source.timeout_pinned().expect("timeout must be set");
        let ptr = held.as_raw_ptr();
        assert_eq!(held.as_duration(), Duration::new(60, 123_456_789));
        {
            let mut inner = source.inner.borrow_mut();
            inner.wakers.result = Some(Ok(0));
            inner.latency_sensitive = true;
        }
        source.add_waiter_single(std::task::Waker::noop());

        assert_eq!(
            source.set_timeout(Duration::from_secs(5)),
            Some(Duration::new(60, 123_456_789))
        );
        drop(source);

        assert_eq!(held.as_duration(), Duration::new(60, 123_456_789));
        let ts = unsafe { std::ptr::read(ptr) };
        assert_eq!(ts.tv_sec, 60);
        assert_eq!(ts.tv_nsec, 123_456_789);
        drop(held);
    }

    /// Both finite (`TimeoutSpec::Pinned`) and unbounded (`TimeoutSpec::Max`)
    /// timespec pointers survive later `RefCell<InnerSource>` mutable borrows.
    #[test]
    fn timeout_spec_pointers_survive_inner_source_mutable_borrows() {
        for (spec, expected_sec, expected_nsec) in [
            (TimeoutSpec::from_duration(Duration::new(12, 345)), 12, 345),
            (TimeoutSpec::Max, i64::MAX, 999_999_999),
            (
                TimeoutSpec::from_duration(Duration::MAX),
                i64::MAX,
                999_999_999,
            ),
        ] {
            let source = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::Timeout(spec, 0),
                None,
                None,
            );
            let ptr = match &*source.source_type() {
                SourceType::Timeout(ts, _) => ts.as_raw_ptr(),
                other => panic!("unexpected source type: {other:?}"),
            };

            {
                let mut inner = source.inner.borrow_mut();
                inner.wakers.result = None;
                inner.latency_sensitive = true;
            }
            source.add_waiter_single(std::task::Waker::noop());

            let ts = unsafe { std::ptr::read(ptr) };
            assert_eq!(ts.tv_sec, expected_sec);
            assert_eq!(ts.tv_nsec, expected_nsec);
        }
    }

    /// `SendMsgStorage`'s `msghdr`, `msg_iov`, `iov_base`, and `msg_name`
    /// pointers remain valid under Stacked Borrows and Tree Borrows across
    /// later `RefCell<InnerSource>` mutable borrows and `Debug` formatting for
    /// IPv4, IPv6, and empty-length socket addresses.
    ///
    /// # Safety
    ///
    /// All simulated kernel reads dereference pointers owned by `source` while
    /// `source` is still alive.
    #[test]
    fn send_msg_storage_pointers_survive_inner_source_mutable_borrows() {
        let mut buf4 = DmaBuffer::new(16).unwrap();
        buf4.as_bytes_mut()[..5].copy_from_slice(b"hello");
        buf4.trim_to_size(5);
        let addr4 = nix::sys::socket::SockaddrStorage::from(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            4040,
        )));
        let expected_len4 = nix::sys::socket::SockaddrLike::len(&addr4);

        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::SockSendMsg(SendMsgStorage::new(buf4, addr4)),
            None,
            None,
        );
        let hdr_ptr = match &*source.source_type() {
            SourceType::SockSendMsg(storage) => storage.as_msghdr_ptr(),
            other => panic!("unexpected source type: {other:?}"),
        };

        let _ = format!("{source:?}");
        source.add_waiter_single(std::task::Waker::noop());
        {
            let mut inner = source.inner.borrow_mut();
            inner.wakers.result = Some(Ok(5));
            inner.latency_sensitive = true;
        }

        let hdr = unsafe { std::ptr::read(hdr_ptr) };
        assert_eq!(hdr.msg_iovlen as usize, 1);
        assert_eq!(hdr.msg_namelen, expected_len4);
        let iov = unsafe { std::ptr::read(hdr.msg_iov) };
        assert_eq!(iov.iov_len, 5);
        let payload = unsafe { std::slice::from_raw_parts(iov.iov_base.cast::<u8>(), iov.iov_len) };
        assert_eq!(payload, b"hello");
        let sin = unsafe { std::ptr::read(hdr.msg_name.cast::<libc::sockaddr_in>()) };
        assert_eq!(i32::from(sin.sin_family), libc::AF_INET);
        assert_eq!(u16::from_be(sin.sin_port), 4040);

        let buf6 = DmaBuffer::new(8).unwrap();
        let addr6 = nix::sys::socket::SockaddrStorage::from(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::LOCALHOST,
            6060,
            0,
            0,
        )));
        let source6 = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::SockSendMsg(SendMsgStorage::new(buf6, addr6)),
            None,
            None,
        );
        let hdr6_ptr = match &*source6.source_type() {
            SourceType::SockSendMsg(storage) => storage.as_msghdr_ptr(),
            other => panic!("unexpected source type: {other:?}"),
        };
        source6.add_waiter_single(std::task::Waker::noop());
        let hdr6 = unsafe { std::ptr::read(hdr6_ptr) };
        let sin6 = unsafe { std::ptr::read(hdr6.msg_name.cast::<libc::sockaddr_in6>()) };
        assert_eq!(i32::from(sin6.sin6_family), libc::AF_INET6);
        assert_eq!(u16::from_be(sin6.sin6_port), 6060);

        let mut buf0 = DmaBuffer::new(8).unwrap();
        buf0.as_bytes_mut()[..2].copy_from_slice(b"ok");
        buf0.trim_to_size(2);
        let source0 = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::SockSendMsg(SendMsgStorage::new(buf0, ())),
            None,
            None,
        );
        let hdr0_ptr = match &*source0.source_type() {
            SourceType::SockSendMsg(storage) => storage.as_msghdr_ptr(),
            other => panic!("unexpected source type: {other:?}"),
        };
        let _ = format!("{source0:?}");
        source0.add_waiter_single(std::task::Waker::noop());
        let hdr0 = unsafe { std::ptr::read(hdr0_ptr) };
        assert_eq!(hdr0.msg_namelen, 0);
        assert!(!hdr0.msg_name.is_null());
        assert_eq!(hdr0.msg_iovlen as usize, 1);
        let iov0 = unsafe { std::ptr::read(hdr0.msg_iov) };
        assert_eq!(iov0.iov_len, 2);
        let payload0 =
            unsafe { std::slice::from_raw_parts(iov0.iov_base.cast::<u8>(), iov0.iov_len) };
        assert_eq!(payload0, b"ok");
    }

    /// `RecvMsgStorage`'s `msghdr`, `msg_iov`, `iov_base`, and `msg_name`
    /// pointers survive later `RefCell<InnerSource>` mutable borrows and
    /// `Debug` formatting while the kernel writes payload bytes, peer address,
    /// and `msg_namelen`, and `into_sockaddr` decodes both IPv4 and zero-length
    /// unnamed Unix addresses.
    ///
    /// # Safety
    ///
    /// All simulated kernel reads and writes complete before `extract_source_type`
    /// and `into_sockaddr` inspect the retired storage.
    #[test]
    fn recv_msg_storage_pointers_survive_inner_source_mutable_borrows() {
        assert_eq!(
            std::mem::size_of::<RecvMsgStorage>(),
            std::mem::size_of::<usize>()
        );
        assert_eq!(
            std::mem::size_of::<Option<RecvMsgStorage>>(),
            std::mem::size_of::<usize>()
        );

        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::SockRecvMsg(None, RecvMsgStorage::new()),
            None,
            None,
        );
        let hdr_ptr = {
            let mut buf = DmaBuffer::new(32).unwrap();
            match &mut *source.source_type_mut() {
                SourceType::SockRecvMsg(slot, storage) => {
                    let hdr = unsafe { storage.prepare(buf.as_mut_ptr(), 32) };
                    *slot = Some(buf);
                    hdr
                }
                other => panic!("unexpected source type: {other:?}"),
            }
        };

        let _ = format!("{source:?}");
        source.add_waiter_single(std::task::Waker::noop());
        {
            let mut inner = source.inner.borrow_mut();
            inner.wakers.result = None;
            inner.latency_sensitive = true;
        }

        let peer = nix::sys::socket::SockaddrIn::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5050));
        let peer_len = nix::sys::socket::SockaddrLike::len(&peer);
        unsafe {
            let iov_ptr = std::ptr::addr_of!((*hdr_ptr).msg_iov).read();
            let iov = std::ptr::read(iov_ptr);
            assert_eq!(iov.iov_len, 32);
            std::ptr::copy_nonoverlapping(b"pong".as_ptr(), iov.iov_base.cast::<u8>(), 4);
            let name_ptr = std::ptr::addr_of!((*hdr_ptr).msg_name).read();
            std::ptr::copy_nonoverlapping(
                nix::sys::socket::SockaddrLike::as_ptr(&peer).cast::<u8>(),
                name_ptr.cast::<u8>(),
                peer_len as usize,
            );
            std::ptr::addr_of_mut!((*hdr_ptr).msg_namelen).write(peer_len);
        }

        source.add_waiter_single(std::task::Waker::noop());
        let _ = format!("{source:?}");

        match source.extract_source_type() {
            SourceType::SockRecvMsg(Some(buf), storage) => {
                assert_eq!(&buf.as_bytes()[..4], b"pong");
                let decoded: nix::sys::socket::SockaddrIn =
                    unsafe { storage.into_sockaddr().unwrap() };
                assert_eq!(decoded.ip(), Ipv4Addr::LOCALHOST);
                assert_eq!(decoded.port(), 5050);
            }
            other => panic!("unexpected source type: {other:?}"),
        }

        let mut empty_storage = RecvMsgStorage::new();
        let mut dummy = DmaBuffer::new(8).unwrap();
        let empty_hdr = unsafe { empty_storage.prepare(dummy.as_mut_ptr(), 8) };
        unsafe {
            std::ptr::addr_of_mut!((*empty_hdr).msg_namelen).write(0);
            let unix_addr: nix::sys::socket::UnixAddr = empty_storage.into_sockaddr().unwrap();
            assert!(unix_addr.path().is_none());
        }
    }

    /// `EventFdBuffer`'s raw write pointer survives later
    /// `RefCell<InnerSource>` mutable borrows (including toggling `installed`),
    /// `is_installed()` reads, `Debug` formatting, and multi-cycle reuse,
    /// while isolating kernel payloads keeps `SourceType` compact.
    ///
    /// # Safety
    ///
    /// Simulated kernel writes target the live `EventFdBuffer` owned by
    /// `source` before `source` drops.
    #[test]
    fn eventfd_buffer_pointer_survives_inner_source_mutable_borrows() {
        assert_eq!(
            std::mem::size_of::<EventFdBuffer>(),
            std::mem::size_of::<usize>()
        );
        assert_eq!(
            std::mem::size_of::<Option<EventFdBuffer>>(),
            std::mem::size_of::<usize>()
        );
        assert!(
            std::mem::size_of::<SourceType>() <= 160,
            "SourceType unexpectedly grew to {} bytes",
            std::mem::size_of::<SourceType>()
        );

        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::ForeignNotifier(EventFdBuffer::new(), false),
            None,
            None,
        );

        for count in [1u64, 42u64] {
            let ptr = match &*source.source_type() {
                SourceType::ForeignNotifier(buf, _) => buf.as_mut_ptr(),
                other => panic!("unexpected source type: {other:?}"),
            };

            match &mut *source.source_type_mut() {
                SourceType::ForeignNotifier(_, installed) => *installed = true,
                other => panic!("unexpected source type: {other:?}"),
            }
            assert_eq!(source.is_installed(), Some(true));
            let _ = format!("{source:?}");

            unsafe {
                std::ptr::write(ptr.cast::<u64>(), count);
            }

            match &mut *source.source_type_mut() {
                SourceType::ForeignNotifier(_, installed) => *installed = false,
                other => panic!("unexpected source type: {other:?}"),
            }
            assert_eq!(source.is_installed(), Some(false));
            assert_eq!(unsafe { std::ptr::read(ptr.cast::<u64>()) }, count);
        }
    }

    /// `StatxStorage`'s raw pointer survives later `RefCell<InnerSource>`
    /// mutable borrows, `&mut StatxStorage` retags, and `Debug` formatting
    /// while the kernel writes metadata, preserves pointer-sized niche
    /// optimization, and returns the populated `Statx` via `extract_statx`
    /// once retired.
    ///
    /// # Safety
    ///
    /// Simulated kernel writes target the heap-pinned `Statx` owned by
    /// `source` before `extract_statx` consumes it after completion.
    #[test]
    fn statx_storage_pointer_survives_inner_source_mutable_borrows() {
        assert_eq!(
            std::mem::size_of::<StatxStorage>(),
            std::mem::size_of::<usize>()
        );
        assert_eq!(
            std::mem::size_of::<Option<StatxStorage>>(),
            std::mem::size_of::<usize>()
        );

        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Statx(StatxStorage::new()),
            None,
            None,
        );
        let statx_ptr = match &*source.source_type() {
            SourceType::Statx(storage) => storage.as_mut_ptr(),
            other => panic!("unexpected source type: {other:?}"),
        };

        let _ = format!("{source:?}");
        source.add_waiter_single(std::task::Waker::noop());
        {
            let mut inner = source.inner.borrow_mut();
            if let SourceType::Statx(storage) = &mut inner.source_type {
                fn retag_mut<T>(_: &mut T) {}
                retag_mut(storage);
            }
        }

        unsafe {
            std::ptr::addr_of_mut!((*statx_ptr).stx_size).write(4096);
            std::ptr::addr_of_mut!((*statx_ptr).stx_ino).write(77);
        }
        let _ = format!("{source:?}");

        source.inner.borrow_mut().wakers.result = Some(Ok(0));
        let statx = source.extract_statx().unwrap();
        assert_eq!(statx.stx_size, 4096);
        assert_eq!(statx.stx_ino, 77);
    }

    /// Calling `extract_statx` on an incomplete `Statx` source must panic
    /// rather than reading an unretired kernel buffer.
    #[test]
    #[should_panic(expected = "cannot extract statx from an incomplete or failed statx source")]
    fn extract_statx_while_incomplete_panics() {
        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Statx(StatxStorage::new()),
            None,
            None,
        );
        let _ = source.extract_statx();
    }
}
